import assert from 'node:assert/strict'
import {EventEmitter,once} from 'node:events'
import {fileURLToPath} from 'node:url'
import {chromium} from 'playwright'
import {createServer} from 'vite'
import {replicaName} from '../src/accounts.js'

const owner='owner@example.com',icloud='person@icloud.com',gmail='person@work.example'
const prefs={theme:'light',keyPreset:'gmail',notifications:'none',identities:[]}
const mailboxes=[],links=[],streams=new Set(),liveResponses=new Set(),outbox=new Map()
const events=new EventEmitter()
let generation=0,online=true
const resolveMailbox=address=>mailboxes.find(box=>box.address===address)
const json=(response,status,value)=>{
  response.writeHead(status,{'Content-Type':'application/json','Cache-Control':'no-store'})
  response.end(JSON.stringify(value))
}
async function api(request,response,next){
  const path=new URL(request.url,'http://localhost').pathname
  if(!path.startsWith('/api/'))return next()
  if(!online)return json(response,503,{error:'fixture_offline'})
  const address=request.headers['x-mail-account'],mailboxId=request.headers['x-mail-mailbox']
  const mailbox=resolveMailbox(address)
  const valid=mailbox&&mailbox.id===mailboxId
  if(path==='/api/me')return json(response,200,{email:owner,connected:!!mailboxes.length,icloud_email:resolveMailbox(icloud)?.address||'',mailbox:mailbox||mailboxes[0],mailboxes})
  if(path==='/api/sessions')return json(response,200,[])
  if(path==='/api/accounts'){
    if(request.headers['x-mail-owner']!==owner)return json(response,403,{error:'account_changed_reload_before_retrying'})
    if(request.method==='POST'){
      let body=''
      for await(const chunk of request)body+=chunk
      const {email,provider,password}=JSON.parse(body),canonical=email.toLowerCase(),existing=resolveMailbox(canonical)
      if(address&&(!valid||address!==canonical))return json(response,404,{error:'mailbox_not_found'})
      if(!address&&existing)return json(response,409,{error:'mailbox_already_linked'})
      if(provider==='gmail'&&password.replaceAll(' ','').length!==16)return json(response,400,{error:'gmail_app_password_must_be_16_characters'})
      if(!existing)mailboxes.push({address:canonical,provider,...provider==='gmail'?{id:'generation-'+(++generation)}:{}})
      links.push({address,mailboxId,email:canonical,provider})
      response.writeHead(204,{'X-Mail-Account':canonical});response.end();return
    }
    if(!valid)return json(response,404,{error:'mailbox_not_found'})
    mailboxes.splice(mailboxes.indexOf(mailbox),1)
    response.writeHead(204);response.end();return
  }
  if(!valid||request.headers['x-mail-owner']!==owner){
    response.setHeader('X-Mail-Account-Changed','1')
    return json(response,409,{error:'account_changed'})
  }
  const folder={key:'folder-inbox',name:'INBOX',role:'inbox',uidValidity:7,complete:true,ready:true,total:1,imported:1,unread:0}
  const message={key:'INBOX|7|1',id:'1',uidValidity:7,folder:'INBOX',threadId:'thread-1',syncId:1,subject:'Mail for '+address,from:'sender@example.com',date:address===gmail?'2026-12-01T11:00:00Z':'2026-12-01T10:00:00Z'}
  const archive={...folder,key:'folder-archive',name:address===gmail?'[Gmail]/All Mail':'Archive',role:'archive',total:0,imported:0}
  if(path==='/api/mail/sync/bootstrap'){
    response.writeHead(200,{'Content-Type':'application/x-ndjson'})
    response.end([
      {type:'bootstrap',syncId:1,status:{phase:'live',ready:true,imported:1,total:1},prefs},
      {type:'folder',folder},{type:'folder',folder:archive},{type:'msg',message},{type:'ready',syncId:1},
    ].map(line=>JSON.stringify(line)).join('\n')+'\n');return
  }
  if(path==='/api/mail/sync/stream'){
    streams.add(replicaName(owner,address,mailboxId));liveResponses.add(response)
    response.writeHead(200,{'Content-Type':'text/event-stream','Cache-Control':'no-store'});response.write(': ready\n\n')
    response.on('close',()=>liveResponses.delete(response));return
  }
  if(path==='/api/mail/sync/history')return json(response,200,{messages:[],complete:true})
  if(path==='/api/mail/message')return json(response,200,{...message,bodyPlain:'Contents for '+address})
  if(path==='/api/mail/preferences')return json(response,200,prefs)
  if(path==='/api/mail/push')return json(response,200,{devices:[]})
  if(path==='/api/mail/draft')return json(response,200,{id:'2',folder:'Drafts',validity:7})
  if(path==='/api/mail/mutate'){
    let body='';for await(const chunk of request)body+=chunk
    const mutation=JSON.parse(body)
    if(mutation.op==='move')assert.equal(mutation.target,archive.name)
    events.emit(address+':'+mutation.op,mutation);return json(response,200,{syncId:1})
  }
  if(path==='/api/mail/outbox'){
    if(request.method==='GET')return json(response,200,outbox.has(address)?[outbox.get(address)]:[])
    let body='';for await(const chunk of request)body+=chunk
    const message=JSON.parse(body),job={id:'fixture-send',status:'pending',sendAt:new Date(Date.now()+60000).toISOString(),message}
    outbox.set(address,job);events.emit(address+':send',message);return json(response,202,job)
  }
  if(path==='/api/mail/outbox/fixture-send'&&request.method==='DELETE'){
    const job=outbox.get(address);if(!job)return json(response,404,{error:'wrong_mailbox'})
    outbox.delete(address);events.emit(address+':cancel',job);return json(response,200,job.message)
  }
  return json(response,200,[])
}

const server=await createServer({
  root:fileURLToPath(new URL('../',import.meta.url)),
  server:{host:'127.0.0.1',port:0,watch:null,ws:false},
  plugins:[{name:'synthetic-mailboxes',configureServer(server){server.middlewares.use((request,response,next)=>api(request,response,next).catch(next))}}],
})
const openSettings=page=>page.locator('.quota [data-a="settings"]').click()
const inbox=(page,address)=>page.locator('.rows').getByText('Mail for '+address,{exact:true}).waitFor()
const compose=page=>page.locator('.sbtop [data-a="compose"]').click()
const draft=page=>page.locator('#draft-subject')
const fillLink=async(page,address,password)=>{
  await page.getByLabel('Gmail or Google Workspace address').fill(address)
  await page.getByLabel('App password',{exact:true}).fill(password)
  await page.getByRole('button',{name:'TEST AND LINK'}).click()
}
const clickSwitch=(page,address)=>page.locator('.app :is(.tree,.sc) [data-a="switch-mailbox:'+address+'"]:visible').click()
const mailboxAction=(page,action,address)=>page.locator('.sc [data-a="'+action+':'+address+'"]')
const openMessage=async(page,address)=>{
  await page.locator('.rows').getByText('Mail for '+address,{exact:true}).click()
  await page.locator('.reader').getByText('Contents for '+address,{exact:true}).waitFor()
}
const assertFrom=async(page,address)=>assert((await page.getByLabel('From identity').locator('option:checked').innerText()).includes(address))
const mailboxEvent=(address,event)=>once(events,address+':'+event,{signal:AbortSignal.timeout(10000)}).then(([data])=>data)
const discard=async page=>{
  await page.locator('#compose-form [data-a="discard-draft"]').click()
  await page.locator('#compose-form').waitFor({state:'detached'})
}
let browser
try{
  await server.listen()
  browser=await chromium.launch(process.env.CHROME_BIN?{executablePath:process.env.CHROME_BIN}:{})
  const context=await browser.newContext({viewport:{width:1440,height:900}}),errors=[]
  context.on('weberror',error=>errors.push(error.error().message))
  const origin=server.resolvedUrls.local[0],page=await context.newPage(),other=await context.newPage()
  await page.goto(origin);await page.getByRole('heading',{name:'LINK MAILBOX'}).waitFor()
  await page.getByLabel('iCloud address').fill(icloud)
  await page.getByLabel('App password',{exact:true}).fill('mock-icloud-app-password')
  await page.getByRole('button',{name:'TEST AND LINK'}).click();await inbox(page,icloud)
  assert.deepEqual(links.shift(),{address:undefined,mailboxId:undefined,email:icloud,provider:'icloud'})
  await other.goto(origin);await inbox(other,icloud)
  await compose(page);await draft(page).fill('Local Apple draft');await page.keyboard.press('Escape')
  await openSettings(page)
  await page.getByRole('button',{name:'ADD MAILBOX'}).click()
  await page.getByLabel('Provider').selectOption('gmail')
  await page.getByText('2-Step Verification',{exact:true}).waitFor()
  await fillLink(page,'Person@work.example','invalid fixture')
  await page.getByRole('alert').getByText('Enter the 16-character Google app password.').waitFor()
  await fillLink(page,'Person@work.example','abcd efgh ijkl mnop')
  await inbox(page,gmail);await inbox(other,icloud)
  assert.deepEqual(links[0],{address:undefined,mailboxId:undefined,email:gmail,provider:'gmail'})
  await compose(page);assert.equal(await draft(page).inputValue(),'')
  await draft(page).fill('Local Google draft');await page.keyboard.press('Escape')
  await page.evaluate(()=>{window.scopeSwitchCheck=true})
  await clickSwitch(page,'all');await inbox(page,gmail);await inbox(page,icloud)
  assert.equal(await page.evaluate(()=>window.scopeSwitchCheck),true,'switching must keep the document alive')
  assert.deepEqual(await page.locator('.rows .mb-tag').allTextContents(),['GMAIL','ICLOUD'])
  assert.deepEqual(await page.locator('.rows .mb-tag').evaluateAll(tags=>tags.map(tag=>tag.title)),[gmail,icloud])
  await page.locator('.list .wt').getByText(/ALL INBOXES \/\/ 2 MSG/).waitFor()
  await page.keyboard.press('/');await page.getByLabel('Search mail').fill('mailbox:gmail')
  await page.locator('.list .wt').getByText(/SEARCH ALL \/\/ 1 RESULTS/).waitFor()
  assert.deepEqual(await page.locator('.rows .mb-tag').allTextContents(),['GMAIL'])
  await page.locator('.list [data-a="clear-search"]').click()
  await openMessage(page,gmail);await openMessage(page,icloud)
  await page.locator('.reader .rhead').getByText(/MAILBOX: person@icloud.com/).waitFor()
  page.on('dialog',dialog=>dialog.accept())
  await page.locator('.reader [data-a="reply"]').click();await assertFrom(page,icloud)
  await discard(page)
  await openMessage(page,gmail);await page.locator('.reader [data-a="reply"]').click();await assertFrom(page,gmail)
  await discard(page)
  page.removeAllListeners('dialog')
  await page.keyboard.press('v');await page.locator('.picker .wt').getByText('MOVE_TO // '+gmail).waitFor()
  await page.getByRole('button',{name:/All Mail/}).waitFor();await page.keyboard.press('Escape')
  await page.locator('.sbtop [data-a="compose"]').click()
  const from=page.getByLabel('From identity')
  await from.selectOption({label:'GMAIL · '+gmail});await assertFrom(page,gmail)
  await page.getByLabel('To',{exact:true}).fill('recipient@example.com');await draft(page).fill('Send with Gmail')
  const send=mailboxEvent(gmail,'send')
  await page.locator('#compose-form button[type=submit],#compose-form button:not([type])').first().click()
  assert.equal((await send).from,gmail)
  await page.locator('.stat [data-a="outbox"]').click()
  await page.locator('.outbox-job').getByText(new RegExp(gmail)).waitFor()
  const cancel=mailboxEvent(gmail,'cancel')
  await page.locator('.outbox-job [data-a^="cancel-send:"]').click();assert.equal((await cancel).message.from,gmail)
  await assertFrom(page,gmail)
  page.once('dialog',dialog=>dialog.accept());await discard(page)
  await page.keyboard.press('Control+k');await page.getByLabel('Find command').fill('all mailboxes')
  await page.getByRole('button',{name:'All mailboxes (Consolidated inbox)'}).waitFor();await page.keyboard.press('Escape')
  await page.keyboard.press('*');await page.keyboard.press('a');await page.getByText('2 SELECTED',{exact:true}).waitFor()
  const archiveBoth=Promise.all([icloud,gmail].map(address=>mailboxEvent(address,'move')))
  await page.keyboard.press('e');assert.deepEqual((await archiveBoth).map(mutation=>mutation.target),['Archive','[Gmail]/All Mail'])
  const undoBoth=Promise.all([icloud,gmail].map(address=>mailboxEvent(address,'undoMove')))
  await page.keyboard.press('z');assert((await undoBoth).every(mutation=>mutation.originalTransaction))
  await clickSwitch(page,icloud);await inbox(page,icloud)
  await compose(page);await draft(page).fill('Local Apple draft');await page.keyboard.press('Escape')
  await clickSwitch(page,gmail);await inbox(page,gmail)
  await compose(page);await draft(page).fill('Local Google draft');await page.keyboard.press('Escape')
  const phone=await context.newPage()
  await phone.setViewportSize({width:390,height:844});await phone.goto(origin);await inbox(phone,icloud)
  assert.equal(await phone.getByLabel('Mailbox',{exact:true}).inputValue(),'all')
  await phone.getByLabel('Mailbox',{exact:true}).selectOption(gmail);await inbox(phone,gmail)
  await phone.getByLabel('Folder',{exact:true}).selectOption('sent');await phone.locator('.list .wt').getByText(/GMAIL · SENT/).waitFor()
  await phone.locator('.tabbar [data-a="settings"]').click()
  await mailboxAction(phone,'relink',icloud).waitFor()
  assert.equal(await phone.locator('.sc .wb').evaluate(el=>el.scrollWidth===el.clientWidth),true,'phone Settings must fit without horizontal scrolling')
  assert.equal(await phone.evaluate(()=>document.documentElement.scrollWidth),390)
  await phone.close()
  await clickSwitch(page,icloud);await inbox(page,icloud);await openSettings(page)
  await page.locator('[data-tab="identities"]').click()
  await page.getByRole('group',{name:'Settings mailbox'}).getByRole('button',{name:gmail}).click()
  await page.locator('.sc .k').getByText(gmail,{exact:true}).waitFor()
  await page.locator('[data-tab="account"]').click();await mailboxAction(page,'relink',gmail).click()
  assert.equal(await page.getByLabel('Provider').isDisabled(),true)
  await page.getByLabel('App password',{exact:true}).fill('qrst uvwx yzab cdef')
  await page.getByRole('button',{name:'TEST AND REPLACE'}).click()
  await inbox(page,gmail)
  assert.deepEqual(links[1],{address:gmail,mailboxId:'generation-1',email:gmail,provider:'gmail'})
  await openSettings(page);await clickSwitch(page,icloud);await inbox(page,icloud)
  await compose(page);assert.equal(await draft(page).inputValue(),'Local Apple draft');await page.keyboard.press('Escape')
  await openSettings(page);await clickSwitch(page,gmail);await inbox(page,gmail)
  assert(streams.has(replicaName(owner,icloud)))
  assert(streams.has(replicaName(owner,gmail,'generation-1')))
  online=false
  await page.reload();await inbox(page,gmail)
  await compose(page);assert.equal(await draft(page).inputValue(),'Local Google draft');await page.keyboard.press('Escape')
  online=true
  await openSettings(other);await clickSwitch(other,gmail);await inbox(other,gmail)
  await clickSwitch(page,icloud);await inbox(page,icloud);await openSettings(page)
  page.once('dialog',dialog=>dialog.accept());await mailboxAction(page,'unlink',gmail).click()
  await mailboxAction(page,'unlink',gmail).waitFor({state:'detached'});await page.locator('.tree [data-a=mail]').click()
  await inbox(page,icloud);await inbox(other,icloud)
  assert.equal(resolveMailbox(gmail),undefined)
  await openSettings(page);await page.getByRole('button',{name:'ADD MAILBOX'}).click();await page.getByLabel('Provider').selectOption('gmail')
  await fillLink(page,gmail,'abcd efgh ijkl mnop');await inbox(page,gmail)
  assert.equal(resolveMailbox(gmail).id,'generation-2')
  await compose(page);assert.equal(await draft(page).inputValue(),'');await page.keyboard.press('Escape')
  await openSettings(page);page.once('dialog',dialog=>dialog.accept());await mailboxAction(page,'unlink',gmail).click();await inbox(page,icloud)
  await openSettings(page);page.once('dialog',dialog=>dialog.accept());await mailboxAction(page,'unlink',icloud).click()
  await page.getByRole('heading',{name:'LINK MAILBOX'}).waitFor()
  await page.getByLabel('Provider').selectOption('gmail')
  await page.getByLabel('Gmail or Google Workspace address').waitFor()
  assert.deepEqual(errors,[])
  console.log('Mailbox onboarding, linking, draft isolation, offline reload, cross-tab unlink, and the consolidated Inbox passed.')
}finally{
  await browser?.close()
  for(const response of liveResponses)response.end()
  await server.close()
}
