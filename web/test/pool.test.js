import assert from 'node:assert/strict'
import test from 'node:test'
import {ALL_MAILBOXES as all,mailboxKey} from '../src/accounts.js'
import {message} from '../src/model.js'
import {createReplicaPool} from '../src/replica/pool.js'

const a={address:'me@icloud.com',provider:'icloud',id:'icloud-1'},b={address:'me@work.example',provider:'gmail',id:'gmail-1'}
const account={email:'owner@example.com',mailbox:a,mailboxes:[a,b]},aKey=mailboxKey(a),bKey=mailboxKey(b)
const email=(id,day,extra={})=>({id,uidValidity:7,folder:'INBOX',date:'2026-11-'+day,from:'person@example.com',...extra})

function setup(replies={}){
  const clients=[],events=[],calls=[]
  const pool=createReplicaPool((account,emit)=>{
    const {mailbox}=account,key=mailboxKey(mailbox)
    const client={account,emit,closed:false,close(){this.closed=true},async call(op,args){
      calls.push({key,op,args})
      return replies[op]?.(key,args)
    }}
    clients.push(client)
    return client
  })
  pool.sync(account,event=>events.push(event))
  return {pool,clients,events,calls}
}

test('sync retains active clients, replaces relinks, and closes all replicas on owner change',()=>{
  const {pool,clients,events}=setup(),next={...b,id:'gmail-2'}
  assert.deepEqual(clients.map(client=>client.account.mailbox),[a,b])
  assert.deepEqual(pool.mailboxes(),[a,b])
  assert.equal(pool.get(bKey),pool.forAddress(b.address))
  assert.deepEqual(pool.resolveTargets('missing'),[pool.get(aKey)])
  assert.deepEqual(pool.resolveTargets(bKey),[pool.get(bKey)])
  const aClient=clients[0],bClient=clients[1],forwarded=[]
  pool.sync({...account,mailboxes:[next,a]},event=>forwarded.push(event))
  assert.equal(pool.get(aKey).client,aClient)
  assert.equal(bClient.closed,true)
  assert.equal(pool.get(bKey),undefined)
  assert.deepEqual(pool.mailboxes(),[next,a])
  assert.equal(pool.resolveTargets('missing')[0].mailbox,next)
  bClient.emit({type:'offline'})
  aClient.emit({type:'offline'})
  assert.deepEqual(events,[])
  assert.deepEqual(forwarded,[{type:'offline',mailbox:a,mailboxKey:aKey}])
  pool.sync({...account,email:'other@example.com'})
  assert(clients.slice(0,3).every(client=>client.closed))
  assert.equal(clients.length,5)
  pool.close()
  assert(clients.every(client=>client.closed))
  assert.deepEqual(pool.resolveTargets(all),[])
})

test('mirror, queue, and connectivity update each entry and consolidated folder summaries',async()=>{
  const inbox={name:'INBOX',role:'inbox',unread:4},workInbox={...inbox,unread:9},sent={name:'[Gmail]/Sent Mail',role:'sent',unread:2}
  const ready={phase:'live',ready:true,imported:8,total:8},importing={phase:'importing',ready:true,imported:3,total:20,quota:{used:1}}
  const {pool,clients,events}=setup({folders:key=>{
    const details=key===aKey?[inbox]:[workInbox,sent]
    return {folders:details.map(folder=>folder.name),details,sync:key===aKey?ready:importing}
  }})
  const prefs={vip:['vip@example.com']},rejected=[{id:'failed'}]
  clients[0].emit({type:'mirror',status:ready,folders:[inbox],syncId:14,prefs})
  clients[1].emit({type:'queue',pending:3,rejected})
  assert.equal(pool.get(aKey).syncId,14)
  assert.equal(pool.get(aKey).prefs,prefs)
  assert.equal(events.at(-1).mailboxKey,bKey)
  clients[1].emit({type:'sync-disconnected',error:'Connection lost'})
  assert.equal(pool.get(bKey).offline,true)
  assert.equal(pool.get(bKey).error,'Connection lost')
  clients[1].emit({type:'sync-connected'})
  assert.equal(pool.get(bKey).offline,false)
  assert.equal(pool.get(bKey).error,'')
  const combined=await pool.folders(all)
  assert.deepEqual(combined.folders,['INBOX',sent.name])
  assert.deepEqual(combined.counts,{inbox:13,sent:2})
  assert.deepEqual(combined.sync,{phase:'importing',ready:true,imported:11,total:28})
  assert.deepEqual(combined.perMailbox[1],{mailbox:b,mailboxKey:bKey,unread:9,total:20,phase:'importing',ready:true,error:'',quota:importing.quota,folders:['INBOX',sent.name],folderInfo:[workInbox,sent],pending:3,rejected})
  assert.deepEqual(await pool.folders(a.address),{folders:['INBOX'],folderInfo:[inbox],counts:{inbox:4},sync:ready,perMailbox:[combined.perMailbox[0]]})
  clients[1].emit({type:'auth-required'})
  assert.equal((await pool.folders(all)).sync.phase,'auth_failed')
  clients[1].emit({type:'cleared'})
  assert.deepEqual(pool.get(bKey).counts,{})
  assert.equal(pool.get(bKey).pending,0)
})

test('consolidated query fetches a prefix from each replica, tags threads, and merges results and telemetry',async()=>{
  const first=email('1','03'),second=email('2','01'),work=email('1','04')
  const {pool,calls}=setup({query:(key,args)=>{
    const rows=key===aKey?[first,second]:[work]
    return {emails:rows.slice(args.offset,args.offset+args.limit).map(row=>({...row,threadMessages:[row],actionMessages:[row]})),
      total:key===aKey?10:4,loaded:rows.length,unread:1,partial:key===aKey,folder:'INBOX',
      search:key===aKey?{localMS:8,bodyMS:null,server:{running:true,ms:null,error:''}}:{localMS:4,bodyMS:12,server:{running:false,ms:17,error:'Server unavailable'}}}
  }})
  const result=await pool.query(all,{folder:'inbox',search:'hello',offset:1,limit:2})
  assert.deepEqual(calls.map(call=>call.args),Array(2).fill({folder:'inbox',search:'hello',offset:0,limit:3}))
  assert.equal(result.total,14)
  assert.equal(result.loaded,3)
  assert.equal(result.unread,2)
  assert.equal(result.partial,true)
  assert.deepEqual(result.search,{localMS:8,bodyMS:12,server:{running:true,ms:17,error:'Server unavailable'}})
  assert.deepEqual(result.emails.map(row=>row.id),['1','2'])
  const single=await pool.query(b.address,{folder:'inbox',offset:0,limit:1})
  assert.equal(single.folder,'INBOX')
  const tagged=single.emails[0]
  for(const row of [tagged,...tagged.threadMessages,...tagged.actionMessages]){
    assert.deepEqual([row.mailbox,row.mailboxKey,row.provider,row.mailboxId],[b.address,bKey,b.provider,b.id])
  }
  assert.notEqual(message(tagged,tagged.folder).id,message(result.emails[0],'INBOX').id)
  assert.equal(message(tagged,tagged.folder).bodyKey,message(result.emails[0],'INBOX').bodyKey)
})

test('work across snoozed replicas sorts wake times and keeps Someday last',async()=>{
  const row=email('1','01'),early={...row,snoozeUntil:'2026-11-06'},late={...row,id:'2',snoozeUntil:'2026-11-08'}
  const {pool}=setup({query:key=>({emails:key===aKey?[late,row]:[early],total:1,loaded:1})})
  const result=await pool.query(all,{folder:'Snoozed'})
  assert.deepEqual(result.emails.map(row=>[row.mailboxKey,row.snoozeUntil]),[[bKey,early.snoozeUntil],[aKey,late.snoozeUntil],[aKey,undefined]])
})

test('search operators filter replicas and leave phrases and search telemetry keys intact',async()=>{
  const search='MAILBOX:GmAiL account:"ME@WORK.EXAMPLE" subject:"Project Docs" "body text"'
  const {pool,calls}=setup({query:(_,{search})=>({emails:[email('1','04',{searchQuery:search})],total:1,loaded:1})})
  const result=await pool.query(all,{search})
  assert.deepEqual(result.emails.map(row=>[row.mailboxKey,row.searchQuery]),[[bKey,search]])
  await pool.searchBodies(all,search)
  await pool.remoteSearch(all,search,true)
  assert.deepEqual(calls.map(({key,op,args})=>[key,op,args.search]),['query','search-bodies','remote-search'].map(op=>[bKey,op,'subject:"Project Docs" "body text"']))
  assert.equal(calls.at(-1).args.retry,true)
  assert.deepEqual((await pool.query(a.address,{search})).emails,[])
  assert.equal((await pool.query(all,{search:'account:work'})).emails[0].mailboxKey,bKey)
  assert.equal(calls.at(-1).args.search,'')
  assert.deepEqual(await pool.searchBodies(all,'account:work'),[])
  await pool.cancelSearch()
  assert.deepEqual(calls.slice(-2).map(({key,op})=>[key,op]),[[aKey,'cancel-search'],[bKey,'cancel-search']])
})

test('transactions, bodies, prefetch, contacts and maintenance route to the intended replicas',async()=>{
  const {pool,calls}=setup({transactions:()=>[{id:'shared'}],body:key=>key,contacts:key=>key===aKey?['Peer <peer@example.com>']:['peer@example.com','Friend <friend@example.com>']})
  const transactions=await pool.transactions(all)
  assert.deepEqual(transactions.map(tx=>[tx.id,tx.mailboxKey,tx.mailbox]),[['shared',aKey,a.address],['shared',bKey,b.address]])
  assert.equal((await pool.transactions(a.address)).length,1)
  const params={folder:'INBOX',key:'INBOX|7|1',id:'1',validity:7}
  assert.equal(await pool.body(b,params),bKey)
  assert.strictEqual(calls.at(-1).args,params)
  await assert.rejects(pool.body({...b,id:'unlinked'},params),/not linked/)
  await pool.prefetch(new Map([[aKey,[message(email('1','01'),'INBOX',a)]],[bKey,[email('2','01')]]]))
  assert.deepEqual(calls.slice(-2).map(({key,args})=>[key,args.messages[0].id]),[[aKey,'1'],[bKey,'2']])
  assert.deepEqual(await pool.contacts(all,'example'),['Friend <friend@example.com>','peer@example.com'])
  await pool.refresh(b.address)
  await pool.retry(all)
  await pool.clear(aKey)
  await pool.clearAll()
  assert.deepEqual(calls.slice(-6).map(({key,op})=>[key,op]),[[bKey,'refresh'],[aKey,'retry'],[bKey,'retry'],[aKey,'clear'],[aKey,'clear'],[bKey,'clear']])
})

test('extending pages with equal timestamps preserves the worker prefix',async()=>{
  const rows={[aKey]:[email('9','03'),email('1','03')],[bKey]:[email('2','03')]}
  const {pool}=setup({query:(key,{limit})=>({emails:rows[key].slice(0,limit),total:rows[key].length,loaded:rows[key].length})})
  const pages=await Promise.all([0,1,2].map(offset=>pool.query(all,{offset,limit:1})))
  assert.deepEqual(pages.flatMap(page=>page.emails.map(row=>row.id)),['9','1','2'])
})

test('a failed replica leaves successful consolidated results available as partial',async()=>{
  const {pool}=setup({query:key=>{
    if(key===bKey)throw new Error('Storage unavailable')
    return {emails:[email('1','03')],total:1,loaded:1}
  }})
  const result=await pool.query(all)
  assert.deepEqual(result.emails.map(row=>row.mailboxKey),[aKey])
  assert.equal(result.partial,true)
  await assert.rejects(pool.query(bKey),/Storage unavailable/)
})
