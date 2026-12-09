import {ALL_MAILBOXES,mailboxKey} from '../accounts.js'
import {address,aggregateCounts,mailboxMatches,mergeConsolidatedRows,role,searchTokens} from '../model.js'
import {openReplica} from './client.js'

const initialStatus=()=>({phase:'connecting',ready:false,imported:0,total:0})
const countsFor=folders=>Object.fromEntries(folders.map(folder=>[folder.role||role(folder.name),folder.unread||0]))
const sum=(items,key)=>items.reduce((total,item)=>total+(item[key]||0),0)

function splitSearch(search){
  const terms=[],filters=[]
  for(const token of searchTokens(search)){
    const operator=token.match(/^(?:mailbox|account):(.*)$/is)
    if(operator)filters.push(operator[1].replace(/^"|"$/g,''))
    else terms.push(token)
  }
  return {search:filters.length?terms.join(' '):search,filters}
}

function tagRow(row,entry,search){
  const {mailbox,mailboxKey}=entry
  const tagged={...row,mailbox:mailbox.address,mailboxId:mailbox.id,provider:mailbox.provider,mailboxKey}
  if(row.searchQuery!==undefined)tagged.searchQuery=search
  for(const key of ['threadMessages','actionMessages'])if(row[key])tagged[key]=row[key].map(item=>tagRow(item,entry,search))
  return tagged
}

function combineSearch(results){
  const searches=results.map(result=>result.search).filter(Boolean)
  if(!searches.length)return null
  const max=(rows,key)=>rows.reduce((value,row)=>row[key]==null?value:Math.max(value??0,row[key]),null)
  const servers=searches.map(search=>search.server).filter(Boolean)
  return {localMS:max(searches,'localMS'),bodyMS:max(searches,'bodyMS'),server:servers.length?{
    running:servers.some(server=>server.running),ms:max(servers,'ms'),error:[...new Set(servers.map(server=>server.error).filter(Boolean))].join('; ')
  }:null}
}

export function createReplicaPool(open=openReplica){
  let active=new Map(),owner,onEvent
  const entries=()=>[...active.values()]
  const get=key=>active.get(key)
  const forAddress=address=>entries().find(entry=>entry.mailbox.address===address)
  const resolveEntry=value=>typeof value==='string'?get(value)||forAddress(value):get(mailboxKey(value))
  const resolveTargets=scope=>scope===ALL_MAILBOXES?entries():[resolveEntry(scope)||entries()[0]].filter(Boolean)
  const call=(entry,op,args)=>entry.client?entry.client.call(op,args):Promise.reject(new Error(entry.error||'Replica is not available'))
  const run=(targets,op,args)=>Promise.all(targets.map(entry=>call(entry,op,args)))
  const close=()=>{
    const previous=entries()
    active.clear()
    for(const entry of previous)entry.client?.close()
  }

  function updateFolders(entry,folderInfo,folders=folderInfo.map(folder=>folder.name)){
    Object.assign(entry,{folderInfo,folders,counts:countsFor(folderInfo)})
  }

  function sync(account,listener=onEvent){
    onEvent=listener
    if(owner!==account?.email){close();owner=account?.email}
    const wanted=new Map((account?.mailboxes||[]).map(mailbox=>[mailboxKey(mailbox),mailbox]))
    for(const [key,entry] of active)if(!wanted.has(key)){
      active.delete(key)
      entry.client?.close()
    }
    for(const [key,mailbox] of wanted){
      const existing=get(key)
      if(existing?.client){existing.mailbox=mailbox;continue}
      const entry={mailbox,mailboxKey:key,client:null,status:initialStatus(),folders:[],folderInfo:[],counts:{},pending:0,rejected:[],syncId:0,offline:false,error:'',prefs:{vip:[]}}
      active.set(key,entry)
      const receive=event=>{
        if(get(key)!==entry)return
        if(event.type==='mirror'){
          entry.syncId=event.syncId??entry.syncId
          entry.status=event.status||entry.status
          entry.prefs=event.prefs||entry.prefs
          if(event.folders)updateFolders(entry,event.folders)
        }
        if(event.type==='queue'){
          entry.pending=event.pending
          entry.rejected=event.rejected
        }
        if(event.type==='sync-connected'){entry.offline=false;entry.error=''}
        if(['offline','sync-disconnected','auth-required'].includes(event.type))entry.offline=true
        if(event.type==='auth-required')entry.status={...entry.status,phase:'auth_failed'}
        if(event.error)entry.error=event.error
        if(event.type==='cleared'){
          updateFolders(entry,[])
          Object.assign(entry,{status:initialStatus(),syncId:0,pending:0,rejected:[],prefs:{vip:[]}})
        }
        onEvent?.({...event,mailbox:entry.mailbox,mailboxKey:key})
      }
      try{
        entry.client=open({...account,connected:true,mailbox},receive)
        entry.client.ready?.catch(error=>{
          if(entry.error!==error.message)receive({type:'storage-error',error:error.message})
        })
      }catch(error){receive({type:'storage-error',error:error.message})}
    }
    active=new Map([...wanted.keys()].map(key=>[key,get(key)]))
  }

  async function folders(scope){
    const targets=resolveTargets(scope)
    await Promise.all(targets.map(async entry=>{
      const previous=entry.folderInfo,status=entry.status
      try{
        const result=await call(entry,'folders')
        if(entry.folderInfo===previous)updateFolders(entry,result.details,result.folders)
        if(entry.status===status&&result.sync&&!(entry.offline&&status.phase==='auth_failed'))entry.status=result.sync
      }catch(error){entry.error=error.message}
    }))
    const perMailbox=targets.map(({mailbox,mailboxKey,status,error,counts,folders,folderInfo,pending,rejected})=>({
      mailbox,mailboxKey,unread:counts.inbox||0,total:status.total||0,phase:status.phase,ready:status.ready,
      error:status.error||error,quota:status.quota??null,folders,folderInfo,pending,rejected
    }))
    if(scope!==ALL_MAILBOXES){
      const entry=targets[0]
      return {folders:entry?.folders||[],folderInfo:entry?.folderInfo||[],counts:entry?.counts||{},sync:entry?.status||initialStatus(),perMailbox}
    }
    const folderInfo=[...new Map(targets.flatMap(entry=>entry.folderInfo).map(folder=>[folder.name,folder])).values()]
    const statuses=targets.map(entry=>entry.status)
    const ready=!!statuses.length&&statuses.every(status=>status.ready)
    const phase=['auth_failed','importing','reconnecting'].find(phase=>statuses.some(status=>status.phase===phase))||
      (statuses.length&&statuses.every(status=>status.phase==='live')?'live':'connecting')
    return {folders:folderInfo.map(folder=>folder.name),folderInfo,counts:aggregateCounts(targets.map(entry=>entry.counts)),
      sync:{phase,ready,imported:sum(statuses,'imported'),total:sum(statuses,'total')},perMailbox}
  }

  function searchTargets(scope,query){
    const {search,filters}=splitSearch(query||'')
    const targets=resolveTargets(scope).filter(({mailbox})=>filters.every(filter=>mailboxMatches({mailbox:mailbox.address,provider:mailbox.provider},filter)))
    return {targets,search}
  }

  async function query(scope,args={}){
    const folder=args.folder||'inbox',offset=args.offset||0,limit=args.limit||100
    const {targets,search}=searchTargets(scope,args.search)
    const all=scope===ALL_MAILBOXES
    const requests=targets.map(async entry=>{
      const options=args.search===undefined?args:{...args,search}
      const result=await call(entry,'query',all?{...options,folder:role(folder),offset:0,limit:offset+limit}:options)
      return {...result,emails:result.emails.map(row=>tagRow(row,entry,args.search))}
    })
    if(!all&&requests.length)return requests[0]
    const settled=await Promise.allSettled(requests)
    const results=settled.flatMap(result=>result.status==='fulfilled'?[result.value]:[])
    if(!results.length&&settled.length)throw settled[0].reason
    // Keep each worker's order on ties so extending its prefix cannot shift messages from earlier pages.
    const emails=mergeConsolidatedRows(results.map(result=>result.emails),folder,(a,b)=>a.mailboxKey.localeCompare(b.mailboxKey)).slice(offset,offset+limit)
    return {emails,folder,total:sum(results,'total'),loaded:sum(results,'loaded'),unread:sum(results,'unread'),
      partial:results.length!==settled.length||results.some(result=>result.partial),search:combineSearch(results)}
  }

  async function transactions(scope){
    const batches=await Promise.all(resolveTargets(scope).map(async entry=>(await call(entry,'transactions')).map(tx=>({...tx,mailboxKey:entry.mailboxKey,mailbox:entry.mailbox.address}))))
    return batches.flat()
  }

  function searchAcross(scope,query,op,options){
    const {targets,search}=searchTargets(scope,query)
    return search?run(targets,op,{search,...options}):Promise.resolve([])
  }

  return {
    sync,get,forAddress,entries,mailboxes:()=>entries().map(entry=>entry.mailbox),resolveTargets,folders,query,transactions,
    searchBodies:(scope,search)=>searchAcross(scope,search,'search-bodies'),
    remoteSearch:(scope,search,retry=false)=>searchAcross(scope,search,'remote-search',{retry}),
    cancelSearch:()=>run(entries(),'cancel-search'),
    body(mailboxOrKey,params){
      const entry=resolveEntry(mailboxOrKey)
      return entry?call(entry,'body',params):Promise.reject(new Error('Mailbox is not linked'))
    },
    prefetch(itemsByMailbox){
      const groups=itemsByMailbox instanceof Map?[...itemsByMailbox]:Object.entries(itemsByMailbox)
      return Promise.all(groups.map(([key,messages])=>{
        const entry=resolveEntry(key)
        return entry&&call(entry,'prefetch',{messages:messages.map(row=>{
          const item=row.threadMessages?.at(-1)||row
          return {...item,id:item.uid??item.id,pendingLocation:row.pendingLocation||item.pendingLocation}
        })})
      }))
    },
    async contacts(scope,query){
      const results=await run(resolveTargets(scope),'contacts',{query})
      return [...new Map(results.flat().map(contact=>[address(contact).toLowerCase(),contact])).values()].sort((a,b)=>a.localeCompare(b)).slice(0,12)
    },
    refresh:scope=>run(resolveTargets(scope),'refresh'),
    retry:scope=>run(resolveTargets(scope),'retry'),
    clear(mailboxOrKey){
      const entry=resolveEntry(mailboxOrKey)
      return entry?call(entry,'clear'):Promise.reject(new Error('Mailbox is not linked'))
    },
    clearAll:()=>run(entries(),'clear'),
    close
  }
}
