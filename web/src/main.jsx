import {editableRule} from './rules.js'
import {wantsNotification} from './notifications.js'
import {keyBindings,keyStroke,bindingConflict} from './keyboard.js'
import './style.css'
import { request, setOwner, getAccount, saveMailbox, removeMailbox, downloadAttachment, attachmentBlob, proxyImage, requestForMailbox } from './api.js'
import {winOp,unmax,layout,shouldSnap,clampGeo,loadWins,saveWins,WINS} from './windows.js'
import { authView, connectView, syncView, mailView, messageRows, paintSelection, paletteItems, current, visible } from './views.js'
import {revealRow} from './list-window.js'
import {readerFonts} from './reader-fonts.js'
import {startupWindow} from './startup-window.js'
import { message, targetFolderFor, role, SYSTEM_FOLDERS, COLORS, rebase, recipients,replyRecipients,snoozeOptions,unsubscribeLinks,searchTokens } from './model.js'
import { W, prog, esc } from './design.js'
import {createReplicaPool} from './replica/pool.js'
import {safeRichHTML} from './rich-text.js'
import {morph} from './morph.js'
import {sizeEmailFrame} from './email-frame.js'
import {ALL_MAILBOXES,defaultScope,forgetMailboxes,mailboxCacheKey,mailboxKey,normalizeAccount,offlineAccount,rememberMailboxes,sameMailbox,selectedMailbox,selectScope} from './accounts.js'

const root=document.getElementById('root')
root.addEventListener('load',event=>{if(event.target.matches?.('.email-frame'))sizeEmailFrame(event.target)},true)
const params=new URLSearchParams(location.search)
const s={account:null,scope:'',perMailbox:[],linkEmail:'',linkProvider:'icloud',linkError:'',busy:false,error:'',notice:'',view:'mail',tab:'account',folder:'inbox',folders:[],msgs:[],total:0,counts:{},prefs:{},bodies:{},cur:0,picked:[],filter:'all',search:'',q:'',focus:'list',overlay:null,pal:'',palI:0,pickI:0,pickQuery:'',chord:null,compose:null,draft:null,draftStatus:'',loading:false,sending:false,bodyError:'',pending:0,offline:!navigator.onLine,...loadWins(),desktop:matchMedia('(min-width:761px)').matches,mobilePane:'list',signal:localStorage.getItem('mail.signal')==='true',theme:localStorage.getItem('mail.theme')||(matchMedia('(prefers-color-scheme: dark)').matches?'dark':'light')}
const pool=createReplicaPool()
const activeEntry=()=>pool.forAddress(s.account?.mailbox?.address)
const activeClient=()=>activeEntry()?.client
const entryFor=mail=>pool.get(mail?.mailboxKey)||(!mail?.mailboxKey?activeEntry():undefined)
const clientFor=mail=>entryFor(mail)?.client
const mailboxFor=mail=>entryFor(mail)?.mailbox
const binding=entry=>({mailbox:entry.mailbox.address,mailboxId:entry.mailbox.id,mailboxKey:entry.mailboxKey})
const settingsEntry=()=>pool.forAddress(s.settingsMailbox)||activeEntry()
const perMailboxTab=()=>s.view==='settings'&&['identities','rules','notifications'].includes(s.tab)
const settingPrefs=()=>settingsEntry()?.prefs||{}
const settingsRequest=(path,options)=>requestForMailbox(settingsEntry().mailbox,path,options)
const destination=(entry,name)=>targetFolderFor(entry?.folderInfo,entry?.folders||[],name)
const usePrefs=prefs=>{s.prefs=prefs;s.theme=prefs.theme==='system'?(matchMedia('(prefers-color-scheme: dark)').matches?'dark':'light'):prefs.theme||s.theme;s.signal=!!prefs.signal}
const persistDraft=(draft=s.draft)=>draft&&clientFor(draft)?.call('put',{store:'drafts',key:'current',value:draft})
const report=err=>say(errorText(err),true)
const receive=event=>onReplicaEvent(event).catch(report)
let scopeRevision=0
let folderGeneration=0, toastTimer, countdownTimer, chordTimer, draftTimer,searchTimer
let actionWrites=Promise.resolve()
function writeActions(write){
  const saved=actionWrites.then(write)
  actionWrites=saved.catch(()=>{})
  return saved
}
let rulePreviewTimer
let savingDraft=false, draftRevision=0
// Every keystroke is already saved locally; each server draft save is an APPEND plus a delete and a Drafts reconcile.
const DRAFT_SAVE_DELAY=30000
let bodyRequests=new Map(),bodyRevision=0
let renderedOverlay,renderedCompose,renderedToast,pointerBusy=false,drawPending=false
let listFrame
root.addEventListener('scroll',event=>{
  if(!event.target.classList.contains('rows'))return
  const list=event.target
  if(list.scrollTop===(s.listScroll||0)&&list.clientHeight===s.listHeight)return
  s.listScroll=list.scrollTop;s.listHeight=list.clientHeight
  cancelAnimationFrame(listFrame)
  listFrame=requestAnimationFrame(()=>{if(list.isConnected&&!pointerBusy)morph(list,messageRows(s))})
},true)

const setWin=(w,op)=>{s.wins=winOp(s.wins,w,op);saveWins(s)}
matchMedia('(min-width:761px)').addEventListener('change',e=>{s.desktop=e.matches;draw()})
function draw() {
  if(s.leaving)return
  if(pointerBusy){drawPending=true;return}
  drawPending=false
  const listHeight=root.querySelector('.rows')?.clientHeight;if(listHeight)s.listHeight=listHeight
  const rowHeight=root.querySelector('.rows .row')?.getBoundingClientRect().height;if(rowHeight)s.rowHeight=rowHeight
  const dayHeight=root.querySelector('.day')?.getBoundingClientRect().height;if(dayHeight)s.dayHeight=dayHeight
  if(s.overlay!=='preview'&&s.preview){if(s.preview.url)URL.revokeObjectURL(s.preview.url);s.preview.pdf?.destroy().catch(()=>{});s.preview=null}
  document.documentElement.dataset.theme=s.theme
  document.documentElement.dataset.density=s.prefs.density||'default'
  document.documentElement.dataset.readingFont=s.prefs.readingFont||'sans'
  document.documentElement.dataset.motion=s.prefs.motion||'system'
  const focus=document.activeElement, id=focus?.id
  const selection=typeof focus?.selectionStart==='number'?[focus.selectionStart,focus.selectionEnd]:null
  const richSelection=focus?.isContentEditable&&window.getSelection()?.rangeCount?window.getSelection().getRangeAt(0):null
  let richOffset=null
  if(richSelection&&focus.contains(richSelection.startContainer)){const range=richSelection.cloneRange();range.selectNodeContents(focus);range.setEnd(richSelection.startContainer,richSelection.startOffset);richOffset=range.toString().length}
  const scrolls=[...root.querySelectorAll('.rows,.rc,.sc .wb')].map(el=>[el.className,el.scrollTop])
  s.mailboxPrefs=new Map(pool.entries().map(entry=>[entry.mailboxKey,entry.prefs]))
  const moveEntry=entryFor(current(s))
  s.settingsData=settingsEntry();s.moveMailbox=moveEntry?.mailbox.address;s.moveFolders=moveEntry?.folders||[]
  s.fromOptions=s.draft?pool.entries().flatMap(entry=>{
    const primary=entry.prefs.identities?.find(identity=>identity.address===entry.mailbox.address)
    return [{...primary,address:entry.mailbox.address},...(entry.prefs.identities||[]).filter(identity=>identity.address!==entry.mailbox.address)].map(identity=>({...identity,mailbox:entry.mailbox,value:JSON.stringify([entry.mailboxKey,identity.address])}))
  }):[]
  morph(root,s.account===null?`<main class="loading-screen dots">${W('SYSTEM_STATUS',`<div class="form-grid"><div class="disp">${s.error?'CONNECTION: FAILED':'LOADING_ACCOUNT'}</div>${s.error?`<div role="alert">${esc(s.error)}</div><button class="btn" data-a="retry-start">TRY AGAIN</button>`:prog(0)}</div>`,{on:1,cls:'pop',noctl:true})}</main>`:s.account===false?authView(s):!s.account.connected||s.view==='link'?connectView(s):s.sync&&!s.enteredInbox&&s.scope!==ALL_MAILBOXES&&s.sync.phase!=='auth_failed'&&(!s.sync.ready||s.sync.phase==='importing')?syncView(s):mailView(s))
  if(renderedOverlay===s.overlay)root.querySelectorAll('.ov:not(.compose)').forEach(el=>el.classList.remove('m-open'))
  if(renderedCompose===s.compose)root.querySelector('.compose')?.classList.remove('m-open')
  if(renderedToast===s.toast)root.querySelector('.toast')?.classList.remove('m-toast')
  renderedOverlay=s.overlay;renderedCompose=s.compose;renderedToast=s.toast
  for(const [cls,y] of scrolls){const el=[...root.querySelectorAll('.rows,.rc,.sc .wb')].find(el=>el.className===cls);if(el)el.scrollTop=cls==='rows'?(s.listScroll||0):y}
  const list=root.querySelector('.rows');if(list){s.listHeight=list.clientHeight;list.scrollTop=s.listScroll||0}
  const authWindow=root.querySelector('.auth-window')
  if(authWindow){authWindow.classList.toggle('collapsed',!!s.authMin);authWindow.classList.toggle('expanded',!!s.authMax);const title=authWindow.querySelector('.wt');if(s.authMin){title.setAttribute('role','button');title.tabIndex=0;title.setAttribute('aria-label','Restore sign-in form')}}
  const active=id&&document.getElementById(id)
  if(active){active.focus({preventScroll:true});if(selection)active.setSelectionRange?.(...selection)}
  else if(s.keyEdit)document.getElementById('key-capture')?.focus()
  else if(s.overlay==='palette')document.getElementById('pq')?.focus()
  else if(s.overlay==='search')document.getElementById('sq')?.focus()
  else if(s.overlay==='move')document.getElementById('pick-query')?.focus()
  else if(s.overlay==='new-folder')document.getElementById('folder-name')?.focus()
  else if(s.overlay==='snooze-date')document.getElementById('snooze-at')?.focus()
  else if(s.overlay==='folder-settings')document.getElementById('rename-folder')?.focus()
  const dialog=root.querySelector('[role="dialog"][aria-modal="true"]')
  if(dialog&&!dialog.contains(document.activeElement)){dialog.tabIndex=-1;(dialog.querySelector('input,textarea,button,a[href],select')||dialog).focus({preventScroll:true})}
  if(active?.isContentEditable&&richOffset!==null){const walker=document.createTreeWalker(active,NodeFilter.SHOW_TEXT);let node;while((node=walker.nextNode())){if(richOffset<=node.length){const range=document.createRange();range.setStart(node,richOffset);range.collapse(true);window.getSelection().removeAllRanges();window.getSelection().addRange(range);break}richOffset-=node.length}}
}
function say(text,error=false,undo=false) {clearTimeout(toastTimer);clearInterval(countdownTimer);s.toast={text,error,undo,created:Date.now(),duration:error?10000:5000};draw();toastTimer=setTimeout(()=>{s.toast=null;draw()},s.toast.duration)}
function queuedSend(job){
 const remaining=Date.parse(job.sendAt)-Date.now()
 say(remaining>31000?'MESSAGE SCHEDULED // '+new Date(job.sendAt).toLocaleString():'MESSAGE QUEUED ON SERVER')
 s.toast.cancelSend=job.actionId;s.toast.sendJob=job
 if(remaining>0&&remaining<=31000){
  s.toast.sendAt=job.sendAt;s.toast.duration=remaining
  clearTimeout(toastTimer);toastTimer=setTimeout(()=>say('DELIVERY STARTING // CHECK OUTBOX'),remaining)
  countdownTimer=setInterval(()=>{const label=root.querySelector('[data-toast-countdown]');if(label)label.textContent='SENDING IN '+Math.max(0,Math.ceil((Date.parse(job.sendAt)-Date.now())/1000))+'S'},250)
 }
 draw()
}
function errorText(err) {
  return ({identity_required:'Sign in with Microapps ID.',account_changed_reload_before_retrying:'Your session or mailbox changed. Reload the page before trying again.',icloud_login_failed_check_app_specific_password:'iCloud rejected the login. Use an app-specific password from account.apple.com.',gmail_app_password_must_be_16_characters:'Enter the 16-character Google app password.',mailbox_already_linked:'This address is already linked. Select it in Account settings to replace its app password.',mailbox_already_linked_to_another_provider:'This address is already linked with a different provider.',valid_email_and_app_specific_password_required:'Enter your mailbox address and app password.',mailbox_not_found:'This mailbox has changed. Reload the page and try again.',gmail_login_failed_check_app_password:'Gmail rejected the login. Check your Google app password and try again.',mailbox_unavailable_check_connection:'Could not open your mailbox. Check your connection or try again.',mail_operation_failed_try_refreshing:'The mail operation failed. Refresh to check its status before retrying.'})[err.message]||err.message
}
async function start() {
  s.error='';draw()
  const selection=selectedMailbox(sessionStorage),wanted=params.get('account'),preferred=wanted||selection?.address
  let account,offline=false
  try{account=normalizeAccount(await getAccount(preferred===ALL_MAILBOXES?'':preferred))}
  catch(err){
    if(!err.status||err.status>=500){account=offlineAccount(localStorage,selection,wanted);offline=!!account}
    if(!account){
      if(err.status===401){s.account=false;forgetMailboxes(localStorage,sessionStorage,selection?.email)}
      else s.error=errorText(err)
      draw();return
    }
  }
  s.offline=offline||!navigator.onLine
  if(!offline)rememberMailboxes(localStorage,account.email,account.mailboxes)
  const saved=selection?.email===account.email?selection:null
  await useAccount(account,wanted===ALL_MAILBOXES?ALL_MAILBOXES:defaultScope(account.mailboxes,saved,wanted),{startup:true,offline})
}
function clearAccountParam(){
  if(!params.has('account'))return
  params.delete('account')
  const url=new URL(location.href);url.searchParams.delete('account');history.replaceState(null,'',url)
}
function setScope(scope){
  const {email,mailboxes}=s.account
  s.scope=mailboxes.length>1&&scope===ALL_MAILBOXES?scope:defaultScope(mailboxes,null,scope)
  const mailbox=mailboxes.find(box=>box.address===s.scope)||mailboxes[0]||null
  s.account={...s.account,mailbox}
  s.settingsMailbox=mailbox?.address||''
  setOwner(email,mailbox?.address,mailbox?.id)
  selectScope(sessionStorage,email,s.scope,mailbox)
}
async function useAccount(account,scope,{startup=false,offline=false}={}){
  const changedOwner=s.account?.email!==account.email
  s.account=account
  if(changedOwner){s.enteredInbox=false;s.perMailbox=[];s.bodies={}}
  setScope(scope)
  pool.sync(s.account,receive)
  if(!account.connected){resetScope();s.linkMode='';s.linkEmail='';s.linkProvider='icloud';s.view='mail';draw();return}
  if(startup)readerFonts().then(fonts=>{s.readerFonts=fonts;draw()}).catch(()=>{})
  await loadScope({startup,offline})
}
function resetScope(){
  scopeRevision++;folderGeneration++;clearTimeout(searchTimer);clearTimeout(draftTimer);pool.cancelSearch().catch(()=>{})
  Object.assign(s,{folder:'inbox',search:'',q:'',filter:'all',msgs:[],total:0,loaded:0,listScroll:0,cur:0,picked:[],
    folderInfo:[],folders:[],counts:{},sync:null,searchInfo:null,compose:null,draft:null,draftStatus:'',outbox:[],overlay:null,
    loading:true,error:'',bodyError:'',mobilePane:'list',focus:'list',openMessages:[],threadMessage:null,expandedThread:null,
    identityForm:null,ruleEditor:null,identitySuggestions:[],rulesStatus:null,sendAt:null,contacts:[],renames:[],localOperations:[]})
}
async function loadScope({startup=false,offline=false}={}){
  const previousReady=s.enteredInbox
  resetScope()
  const revision=scopeRevision,entry=activeEntry()
  if(!entry)return
  if(startup&&s.scope!==ALL_MAILBOXES){
    try{
      const cached=await startupWindow(s.account,s.folder)
      if(cached&&revision===scopeRevision&&!s.msgs.length){
        s.msgs=rebase(cached.snapshot.msgs,cached.transactions).map(row=>({...row,...binding(entry),id:entry.mailboxKey+'|'+(row.bodyKey||row.id)}))
        s.total=cached.snapshot.total;s.sync=cached.sync;s.enteredInbox=true;if(cached.prefs){entry.prefs=cached.prefs;usePrefs(cached.prefs)}draw()
      }
    }catch{ /* The replica reports storage failures. */ }
  }
  if(revision!==scopeRevision)return
  if(!startup&&previousReady)s.enteredInbox=true
  usePrefs(entry.prefs)
  const drafts=Promise.allSettled(pool.resolveTargets(s.scope).map(async target=>{
    const draft=await target.client?.call('get',{store:'drafts',key:'current'})
    return draft&&{...draft,...binding(target)}
  })).then(results=>{
    if(revision!==scopeRevision||s.draft)return
    s.draft=results.map(result=>result.value).filter(Boolean).sort((a,b)=>(b.editedAt||0)-(a.editedAt||0))[0]||null;draw()
  })
  draw()
  if(!offline){loadPreferences();loadOutbox();loadNotifications(startup);loadOperations()}
  await Promise.all([drafts,loadFolders()])
}
async function updateFolders(){
  const revision=scopeRevision,scope=s.scope
  const all=await pool.folders(ALL_MAILBOXES)
  if(revision!==scopeRevision)return false
  s.perMailbox=all.perMailbox
  const entry=activeEntry(),data=scope===ALL_MAILBOXES?all:entry
  if(!data)return false
  s.sync=scope===ALL_MAILBOXES?all.sync:entry.status
  s.folders=data.folders;s.folderInfo=data.folderInfo;s.counts=data.counts
  s.pending=all.perMailbox.reduce((sum,mailbox)=>sum+mailbox.pending,0);s.rejected=all.perMailbox.flatMap(mailbox=>mailbox.rejected)
  const unread=all.counts.inbox||0
  try{if(unread)navigator.setAppBadge?.(unread)?.catch(()=>{});else navigator.clearAppBadge?.()?.catch(()=>{})}catch{}
  return true
}
async function onReplicaEvent(event){
  if(s.leaving)return
  const entry=pool.get(event.mailboxKey)
  if(!entry)return
  const selected=s.scope===ALL_MAILBOXES||s.scope===entry.mailbox.address
  if(event.type==='folder-remapped'){
    const renamed=name=>typeof name==='string'&&(name===event.from||event.delimiter&&name.startsWith(event.from+event.delimiter))?event.to+name.slice(event.from.length):name
    if(s.scope===entry.mailbox.address)s.folder=renamed(s.folder)
    if(settingsEntry()===entry&&s.ruleEditor)for(const action of s.ruleEditor.actions)if(action.action==='move')action.target=renamed(action.target)
    if(s.draft&&entryFor(s.draft)===entry){for(const field of ['replyFolder','draftFolder'])s.draft[field]=renamed(s.draft[field]);await persistDraft()}
    for(const key of Object.keys(s.bodies))if(key.startsWith(entry.mailboxKey+'|'))delete s.bodies[key]
    if(selected)await loadFolder(s.folder,false,true);return
  }
  if(event.type==='search-ready'&&selected&&s.search){await loadFolder(s.folder,false,true);return}
  if(event.type==='bodies-cleared'){bodyRevision++;bodyRequests.clear();for(const key of Object.keys(s.bodies))if(key.startsWith(entry.mailboxKey+'|'))delete s.bodies[key];draw();loadBody();return}
  if(event.type==='mail-arrival'){
    const {mailbox}=entry
    if(entry.notifyEnabled&&wantsNotification(entry.prefs,mailbox.address,event.message)&&globalThis.Notification?.permission==='granted'){
      const registration=await navigator.serviceWorker?.getRegistration();registration?.active?.postMessage({type:'mail-arrival',notification:{title:event.message.from,body:event.message.subject,tag:event.message.key,data:{folder:event.message.folder,id:event.message.id,validity:event.message.uidValidity,owner:s.account.email,account:mailbox.address,mailboxId:mailbox.id}}})
    }return
  }
  if(event.type==='mirror'){
    if(entry===activeEntry()&&event.prefs)usePrefs(event.prefs)
    if(await updateFolders()){draw();if(selected)await loadFolder(s.folder,false,true)}return
  }
  if(['sync-connected','sync-disconnected','offline','auth-required'].includes(event.type)){
    s.offline=!navigator.onLine||pool.resolveTargets(s.scope).every(target=>target.offline&&target.status.phase!=='auth_failed')
    if(event.type==='sync-connected'&&selected)s.error=''
    await updateFolders();draw();return
  }
  if(event.type==='storage-error'&&selected){s.error='Local storage could not be updated: '+event.error;draw()}
  if(event.type==='agent-change'){s.agentChanges=mergeActivity([tagItem(event.change,entry,event.change.syncId),...(s.agentChanges||[])]);draw()}
  if(event.type==='queue'){const previous=s.pending;await updateFolders();draw();if(previous>0&&s.pending===0&&selected&&navigator.onLine)loadFolder(s.folder,false,true)}
  if(event.type==='rejected'){say('Queued action rejected: '+event.transaction.error+' // OPEN PENDING ACTIONS',true);if(event.transaction.kind==='send'&&!s.draft){await restoreDraft(event.transaction.body,entry);s.compose='float';draw()}}
  if(event.type==='ack'&&event.transaction.kind==='send'){await loadOutbox();const status=event.result.status;if(status==='pending')queuedSend(tagItem(event.result,entry));else say(({sent:'MESSAGE ALREADY SENT',sending:'MESSAGE IS SENDING',cancelled:'SEND WAS CANCELLED',uncertain:'DELIVERY IS UNCONFIRMED // CHECK OUTBOX'})[status]||'MESSAGE QUEUED ON SERVER')}
}
async function wakeReplay(){
 try{const registration=await navigator.serviceWorker?.getRegistration();if(registration?.sync)await registration.sync.register('terminal-mail-replay')}catch{}
}
function restoreDraft(draft,entry){
 s.draft={...draft,...binding(entry),editedAt:Date.now(),to:(draft.to||[]).join(', '),cc:(draft.cc||[]).join(', '),bcc:(draft.bcc||[]).join(', ')}
 delete s.draft.transactionId;delete s.draft.sendAt;return persistDraft()
}
async function loadPreferences() {
 const entry=activeEntry(),revision=scopeRevision
 try{const prefs=await requestForMailbox(entry.mailbox,'/api/mail/preferences');if(revision!==scopeRevision)return;entry.prefs=prefs;usePrefs(prefs);await entry.client?.call('put',{store:'settings',key:'preferences',value:prefs});draw()}
 catch(err){if(revision===scopeRevision&&navigator.onLine)say('Preferences could not be loaded. '+errorText(err),true)}
}
async function savePreference(key,value) {
 const entry=perMailboxTab()?settingsEntry():activeEntry(),prefs=entry.prefs,old=prefs[key]
 prefs[key]=value
 if(entry===activeEntry())usePrefs(prefs)
 draw()
 try{await requestForMailbox(entry.mailbox,'/api/mail/preferences',{method:'PATCH',body:JSON.stringify({[key]:value})})}
 catch(err){prefs[key]=old;if(entry===activeEntry())usePrefs(prefs);say('Preference not saved. '+errorText(err),true);return false}
 try{if(key==='stripTracking'){await entry.client.call('clear-bodies');await loadBody()}if(key==='remoteContent'||key==='allowedSenders')await loadRemoteAutomatically()}catch(err){report(err)}
 return true
}
async function canRestoreDraft(entry){
 if(s.sending||s.attaching||savingDraft)return false
 const existing=s.draft||await entry.client.call('get',{store:'drafts',key:'current'})
 if(existing&&!confirm('Restore this message over the local draft in '+entry.mailbox.address+'?'))return false
 clearTimeout(draftTimer);if(s.draft&&entryFor(s.draft)!==entry)await persistDraft();return true
}
const tagItem=(item,entry,id=item.id)=>({...item,...binding(entry),actionId:entry.mailboxKey+'|'+id})
const mergeActivity=changes=>[...new Map(changes.map(change=>[change.actionId,change])).values()].sort((a,b)=>Date.parse(b.at)-Date.parse(a.at)).slice(0,100)
async function mailboxItems(scope,path){
 const results=await Promise.allSettled(pool.resolveTargets(scope).map(async entry=>(await requestForMailbox(entry.mailbox,path)||[]).map(item=>tagItem(item,entry,item.id??item.syncId))))
 if(results.length&&results.every(result=>result.status==='rejected'))throw results[0].reason
 return results.flatMap(result=>result.value||[])
}
async function loadSettings(tab){
 const entry=settingsEntry()
 try{
  if(tab==='agents'){const [clients,changes]=await Promise.all([request('/api/clients'),mailboxItems(ALL_MAILBOXES,'/api/mail/activity')]);s.clients=clients;s.agentChanges=mergeActivity([...changes,...s.agentChanges||[]].filter(change=>pool.get(change.mailboxKey)))}
  if(tab==='account')s.sessions=await request('/api/sessions')
  if(tab==='identities'){const suggestions=await entry.client?.call('identity-suggestions');if(entry===settingsEntry())s.identitySuggestions=suggestions}
  if(tab==='notifications')await loadNotifications()
  if(tab==='rules')await loadRules()
  draw()
 }catch(err){say('Settings could not be loaded: '+errorText(err),true)}
}
async function loadRules(){const entry=settingsEntry(),status=await settingsRequest('/api/mail/rules');if(entry===settingsEntry()){s.rulesStatus=status;draw()}}
function editRule(index){clearTimeout(rulePreviewTimer);s.ruleIndex=index;s.ruleEditor=editableRule(settingPrefs().rules?.[index]);s.rulePreview=null;s.ruleApply=false;draw();queueRulePreview()}
function queueRulePreview(){clearTimeout(rulePreviewTimer);s.rulePreview=null;s.rulePreviewLoading=false;s.rulePreviewRevision=(s.rulePreviewRevision||0)+1;rulePreviewTimer=setTimeout(()=>previewRule(false),300)}
async function previewRule(report=true){
 const editor=s.ruleEditor,revision=s.rulePreviewRevision,form=document.getElementById('rule-form');if(!editor||!form||!(report?form.reportValidity():form.checkValidity()))return
 if(editor.actions.some(action=>action.action==='move'&&!action.target))return
 s.rulePreviewLoading=true;if(report)draw()
 try{const result=await settingsRequest('/api/mail/rules/preview',{method:'POST',body:JSON.stringify({rule:editor})});if(s.ruleEditor===editor&&revision===s.rulePreviewRevision)s.rulePreview=result}
 catch(err){if(report)say('Dry run failed: '+errorText(err),true)}finally{if(s.ruleEditor===editor&&revision===s.rulePreviewRevision){s.rulePreviewLoading=false;draw()}}
}
async function saveRule(){
 if(s.ruleSaving||!s.ruleEditor)return
 if(s.ruleEditor.actions.filter(action=>['move','archive'].includes(action.action)).length>1){say('Use one Move or Archive destination per rule.',true);return}
 const editor=s.ruleEditor,existing=settingPrefs().rules||[],index=existing.findIndex(rule=>rule.id===editor.id),rules=index<0?[...existing,editor]:existing.map(rule=>rule.id===editor.id?editor:rule)
 s.ruleSaving=true;draw()
 try{if(!await savePreference('rules',rules))return;await loadRules();if(s.ruleApply){await settingsRequest('/api/mail/rules/apply',{method:'POST',body:JSON.stringify({digest:s.rulesStatus.digest})});await loadRules()}s.ruleEditor=null;say(s.ruleApply?'RULE SAVED // EXISTING INBOX MAIL QUEUED':'RULE SAVED')}
 catch(err){say('Rule saved; existing mail was not queued. '+errorText(err),true)}finally{s.ruleSaving=false;draw()}
}
function pushDeviceName(){const browser=/Firefox/.test(navigator.userAgent)?'Firefox':/Edg\//.test(navigator.userAgent)?'Edge':/Chrome/.test(navigator.userAgent)?'Chrome':'Safari';return browser+' · '+(navigator.userAgentData?.platform||navigator.platform||'This device')}
const pushKey=entry=>'mail.pushDevice:'+s.account.email+':'+entry.mailboxKey
async function loadNotifications(renew=false){
 const targets=renew?pool.entries():[settingsEntry()]
 s.pushSupported='PushManager' in window&&'serviceWorker' in navigator&&'Notification' in window
 await Promise.all(targets.map(async entry=>{
  if(!entry)return
  try{
   const data=await requestForMailbox(entry.mailbox,'/api/mail/push')
   const legacy=JSON.parse(localStorage.getItem('mail.pushDevice')||'null')
   const id=localStorage.getItem(pushKey(entry))||(legacy?.owner===s.account.email&&sameMailbox(entry.mailbox,{address:legacy.account,id:legacy.mailboxId})?legacy.id:null)
   entry.pushID=id;entry.notifyEnabled=!!data.devices.find(device=>device.id===id);entry.push=data;entry.pushError=''
   if(renew&&id&&s.pushSupported&&Notification.permission==='granted'){
    const registration=await navigator.serviceWorker.ready,subscription=await registration.pushManager.getSubscription()
    if(subscription&&pool.get(entry.mailboxKey)===entry){const device=await registerPush(subscription,entry);data.devices=[...data.devices.filter(candidate=>candidate.id!==device.id),device]}
   }
  }catch(err){entry.pushError=errorText(err)}
 }));draw()
}
async function registerPush(subscription,entry){
 const device=await requestForMailbox(entry.mailbox,'/api/mail/push',{method:'POST',body:JSON.stringify({subscription:subscription.toJSON(),name:pushDeviceName(),zone:Intl.DateTimeFormat().resolvedOptions().timeZone})})
 entry.pushID=device.id;entry.notifyEnabled=true;localStorage.setItem(pushKey(entry),device.id);return device
}
async function enablePush(){
 const entry=settingsEntry()
 if(!s.pushSupported||!entry.push?.publicKey)return
 const permission=await Notification.requestPermission();if(permission!=='granted'){say('Notifications are blocked. Allow them in your browser settings.',true);return}
 try{const registration=await navigator.serviceWorker.ready,encoded=entry.push.publicKey.replace(/-/g,'+').replace(/_/g,'/'),key=Uint8Array.from(atob(encoded),char=>char.charCodeAt(0));const subscription=await registration.pushManager.getSubscription()||await registration.pushManager.subscribe({userVisibleOnly:true,applicationServerKey:key});await registerPush(subscription,entry);if(entry.prefs.notifications==='none'){await requestForMailbox(entry.mailbox,'/api/mail/preferences',{method:'PATCH',body:JSON.stringify({notifications:'all'})});entry.prefs.notifications='all'}await loadNotifications();say('NOTIFICATIONS ENABLED')}catch(err){say('Notifications could not be enabled. '+errorText(err),true)}
}
async function disablePush(id){
 const entry=settingsEntry()
 try{await requestForMailbox(entry.mailbox,'/api/mail/push/'+encodeURIComponent(id),{method:'DELETE',body:'{}'});if(id===entry.pushID){entry.notifyEnabled=false;entry.pushID=null;localStorage.removeItem(pushKey(entry));const legacy=JSON.parse(localStorage.getItem('mail.pushDevice')||'null');if(legacy?.id===id)localStorage.removeItem('mail.pushDevice');if(!pool.entries().some(box=>box.notifyEnabled)){const registration=await navigator.serviceWorker?.getRegistration(),subscription=await registration?.pushManager.getSubscription();await subscription?.unsubscribe()}}await loadNotifications();say('DEVICE NOTIFICATIONS DISABLED')}catch(err){report(err)}
}
async function loadOperations(){
 const revision=scopeRevision
 try{const [local,renames]=await Promise.all([pool.transactions(s.scope),navigator.onLine?mailboxItems(s.scope,'/api/mail/operations'):s.renames]);if(revision!==scopeRevision)return;s.localOperations=local;s.renames=renames;draw()}catch(err){if(s.overlay==='operations')report(err)}
}
async function loadOutbox(){
 const revision=scopeRevision
 try{const jobs=await mailboxItems(s.scope,'/api/mail/outbox');if(revision!==scopeRevision)return;s.outbox=jobs.sort((a,b)=>Date.parse(a.sendAt)-Date.parse(b.sendAt));draw()}catch(err){if(revision===scopeRevision&&s.overlay==='outbox')say('Could not load scheduled messages.',true)}
}
async function loadFolders(){if(await updateFolders())await loadFolder(s.folder,false,true)}
async function loadFolder(folder,more=false,quiet=false) {
  if(!s.account?.connected)return
  const generation=++folderGeneration,scope=s.scope,client=scope!==ALL_MAILBOXES&&activeClient()
  try{
  s.folder=folder;s.bodyError=''
  if(!more&&!quiet){s.msgs=[];s.total=0;s.cur=0;s.listScroll=0;s.picked=[];s.mobilePane='list';s.loading=true;draw()}
  const search=s.search&&searchTokens(s.search).every(token=>/^(mailbox|account):/i.test(token))?s.search+' in:all':s.search
  const result=await pool.query(scope,{folder,filter:s.filter,search,offset:more?s.msgs.length:0,limit:more?100:Math.max(100,s.msgs.length)})
  if(generation!==folderGeneration)return
  const rows=result.emails.map(raw=>{const m=message(search!==s.search?{...raw,searchQuery:s.search}:raw,raw.folder||result.folder);return {...m,f:m.folderRole||m.f}}),focused=current(s)?.id,oldPosition=s.cur
  s.msgs=more?[...s.msgs,...rows]:rows;s.total=result.total;s.loaded=result.loaded;s.searchInfo=result.search;s.partial=result.partial;s.loading=false
  const index=focused?visible(s).findIndex(message=>message.id===focused):-1
  s.cur=quiet&&focused?(index>=0?index:Math.min(oldPosition,visible(s).length-1)):visible(s).length?0:-1
  if(current(s)?.id!==focused){s.expandedThread=null;s.threadMessage=null;s.openMessages=[]}
  if(s.msgs.length)s.enteredInbox=s.enteredInbox||s.sync?.phase!=='importing'
  if(client&&!s.search&&s.filter==='all'&&(rows.length||s.sync?.ready))await client.call('put',{store:'snapshots',key:folder,value:{msgs:s.msgs,total:s.total}})
  if(generation===folderGeneration){draw();loadBody()}
  }catch(err){if(generation===folderGeneration){s.error=errorText(err);s.loading=false;draw()}}
}
function searchMail(text){
 s.q=text;s.search=text;s.cur=0;s.picked=[];clearTimeout(searchTimer);pool.cancelSearch().catch(()=>{});draw();loadFolder(s.folder,false,true)
 const revision=scopeRevision,scope=s.scope
 if(text)searchTimer=setTimeout(async()=>{try{await pool.searchBodies(scope,text);if(revision===scopeRevision&&s.search===text){await loadFolder(s.folder,false,true);if(revision===scopeRevision&&s.search===text&&navigator.onLine)await pool.remoteSearch(scope,text)}}catch(err){if(revision===scopeRevision&&s.search===text)say('Search could not read cached bodies. '+errorText(err),true)}},150)
}
async function loadBody(force=false,target=current(s)) {
  warmNearby(target)
  const latest=target?.threadMessages?.at(-1),m=latest?message(latest,latest.folder):target,entry=entryFor(m)
  if(!entry||!m||m.pendingLocation||target?.pendingLocation||bodyRequests.has(m.id)||s.bodies[m.id]&&!force)return
  const version=bodyRevision,token={};bodyRequests.set(m.id,token);s.bodyError=''
  try{
    if(force)await entry.client.call('remove',{store:'bodies',key:m.bodyKey})
    const body=await pool.body(entry.mailboxKey,{key:m.bodyKey,folder:m.folder,id:m.uid,validity:m.uidValidity})
    if(pool.get(entry.mailboxKey)!==entry||version!==bodyRevision||!s.account?.connected)return
    s.bodies[m.id]={...body,...binding(entry)};prepareBodyHTML(s.bodies[m.id]);loadRemoteAutomatically()
    const focused=current(s);if(focused?.mailboxKey===m.mailboxKey&&(focused.id===m.id||focused.threadId===m.threadId))draw()
  }catch(err){if(version===bodyRevision&&current(s)?.id===m.id){s.bodyError=s.offline?'This message body has not been cached on this device.':errorText(err);draw()}}
  finally{if(bodyRequests.get(m.id)===token)bodyRequests.delete(m.id)}
}
function groupMessages(items){
 const groups=new Map()
 for(const item of items){const key=item.mailboxKey;if(!groups.has(key))groups.set(key,[]);groups.get(key).push(item)}
 return groups
}
function warmNearby(target){
 if(!target)return
 const rows=visible(s),index=rows.findIndex(row=>row.id===target.id)
 const nearby=[target,...rows.slice(index+1,index+4),...rows.slice(Math.max(0,index-2),index)]
 pool.prefetch(groupMessages(nearby.filter(row=>!row.pendingLocation).map(row=>row.threadMessages?.at(-1)||row))).catch(()=>{})
}
root.addEventListener('pointerover',event=>{
 const row=event.target.closest('.row');if(row&&!row.contains(event.relatedTarget))warmNearby(visible(s)[Number(row.dataset.i)])
})
async function markOpenedRead(){
 const m=current(s)
 if((s.desktop||s.mobilePane==='reader')&&!s.picked.length&&m?.un&&m.f!=='drafts')await mutate('read',{read:true})
}
function openLink(mode,mailbox){
  clearTimeout(draftTimer)
  s.linkTarget=mailbox;s.linkMode=mode;s.linkProvider=mailbox?.provider||'icloud'
  s.linkEmail=mailbox?.address||'';s.linkError='';s.overlay=null;s.view='link'
}
async function switchMailbox(address){
  if(address===s.scope||!(address===ALL_MAILBOXES&&s.account.mailboxes.length>1||pool.forAddress(address)))return
  if(s.sending||s.attaching||savingDraft||s.switching||s.changingFrom){say('Wait for the current draft action before switching mailboxes.');return}
  s.switching=true
  try{
    clearTimeout(draftTimer);await persistDraft()
    clearAccountParam();setScope(address);s.view='mail';await loadScope({offline:s.offline})
  }finally{s.switching=false}
}
async function linkAccount(form) {
  if(s.busy||s.leaving)return
  const data=new FormData(form),email=data.get('mailbox-email').trim(),provider=s.linkProvider
  s.linkEmail=email
  if(s.linkMode==='add'&&s.account.mailboxes.some(mailbox=>mailbox.address.toLowerCase()===email.toLowerCase())){
    s.linkError='This address is already linked. Select it in Account settings to replace its app password.';draw();return
  }
  const password=data.get('mailbox-password')
  form.elements.namedItem('mailbox-password').value=''
  s.busy=true;s.linkError='';draw()
  try{
    await persistDraft()
    const address=await saveMailbox({email,password,provider},s.linkMode==='relink',s.linkTarget)
    const account=normalizeAccount(await getAccount(address))
    rememberMailboxes(localStorage,account.email,account.mailboxes)
    clearAccountParam();s.view='mail';s.linkMode='';s.dismissedAuth=null
    await useAccount(account,address)
    pool.retry(address).catch(report)
  }catch(err){s.linkError=errorText(err)}finally{s.busy=false;draw()}
}
async function unlinkMailbox(mailbox){
  const {email,mailboxes}=s.account
  if(!mailbox||s.busy||s.sending||savingDraft||s.attaching||!confirm('Unlink '+mailbox.address+' and clear its local drafts and cache? Mail stays with your provider.'))return
  s.busy=true;draw()
  try{
    clearTimeout(draftTimer);if(s.draft?.mailbox!==mailbox.address)await persistDraft()
    await removeMailbox(mailbox);clearAccountParam()
    const remaining=mailboxes.filter(item=>!sameMailbox(item,mailbox)),scope=s.scope===mailbox.address?remaining[0]?.address:s.scope
    rememberMailboxes(localStorage,email,remaining)
    try{await pool.clear(mailbox)}catch(err){console.error('Could not clear the unlinked mailbox cache',err)}
    for(const key of Object.keys(s.bodies))if(key.startsWith(mailboxKey(mailbox)+'|'))delete s.bodies[key]
    s.view=remaining.length&&s.scope!==mailbox.address?'settings':'mail'
    await useAccount({...s.account,connected:!!remaining.length,mailboxes:remaining},scope)
  }catch(err){report(err)}finally{s.busy=false;draw()}
}
async function logout(){
  if(s.busy||(s.pending||s.draft)&&!confirm('Sign out and clear local drafts and pending changes from this device? Server drafts stay in your mailbox.'))return
  await request('/auth/logout',{method:'POST'})
  forgetMailboxes(localStorage,sessionStorage,s.account.email)
  navigator.clearAppBadge?.()?.catch(()=>{})
  try{await pool.clearAll()}finally{s.leaving=true;location.replace('/')}
}
async function mutate(op,extra={},inverse){
  const selected=s.picked.length?s.msgs.filter(m=>s.picked.includes(m.id)):[current(s)].filter(Boolean)
  if(selected.some(m=>m.pendingLocation||m.actionMessages?.some(raw=>raw.pendingLocation))){say('Wait for the pending move to finish before changing this conversation.');return}
  const items=selected.flatMap(m=>m.actionMessages?.map(raw=>message(raw,raw.folder))||[m])
  const created=Date.now(),group=crypto.randomUUID(),batches=new Map(),unavailable=new Set()
  for(const m of items){
    const entry=entryFor(m);if(!entry?.client)continue
    const id=crypto.randomUUID(),body={op,folder:m.folder,id:m.uid,validity:m.uidValidity,...extra}
    delete body.targetRole
    if(op==='move'){
      body.target=extra.targetRole?destination(entry,extra.targetRole):extra.target
      if(extra.targetRole==='trash'&&m.folder===body.target){body.op='delete';body.permanent=true;delete body.target}
      else if(m.folder===body.target)continue
      else if(!entry.folders.includes(body.target)){unavailable.add(entry.mailbox.address);continue}
    }
    if(!batches.has(entry))batches.set(entry,{transactions:[],undo:[]})
    const batch=batches.get(entry)
    batch.transactions.push({id,path:'/api/mail/mutate',body,kind:'mutation',messageKey:m.bodyKey})
    const undo=inverse?{op,...inverse(m)}:op==='snooze'&&(m.folderRole||m.f)==='snoozed'?{op:'snooze',until:m.snoozeUntil||null}:
      body.op==='move'||op==='snooze'?{op:'undoMove',originalTransaction:id}:null
    if(undo)batch.undo.push({folder:m.folder,id:m.uid,validity:m.uidValidity,...undo,mailboxKey:entry.mailboxKey,created,group})
  }
  if(unavailable.size){say('Destination folder is unavailable in '+[...unavailable].join(', ')+'.',true);return}
  if(!batches.size)return
  if([...batches.values()].some(batch=>batch.transactions.some(tx=>tx.body.permanent))&&!confirm('Permanently delete the selected messages in Trash? This cannot be undone.'))return
  s.overlay=null;s.swipeID=null;s.picked=[]
  for(const m of selected){if(op==='read')m.un=!extra.read;if(op==='flag')m.fl=extra.color||null}
  draw()
  const results=await writeActions(()=>Promise.allSettled([...batches].map(async([entry,batch])=>{
    const undoStack=batch.undo.length?[...(await entry.client.call('get',{store:'settings',key:'undo'})||[]),batch.undo].slice(-20):undefined
    await entry.client.call('queue-batch',{transactions:batch.transactions,undoStack});return batch
  })))
  wakeReplay();await loadFolder(s.folder,false,true)
  const saved=results.flatMap(result=>result.value?[result.value]:[]),count=saved.reduce((sum,batch)=>sum+batch.transactions.length,0)
  if(saved.length!==results.length)say(count+' saved. Some actions could not be saved locally. '+errorText(results.find(result=>result.status==='rejected').reason),true,saved.some(batch=>batch.undo.length))
  else say(op.toUpperCase()+': '+count+' MESSAGE'+(count===1?'':'S')+(s.offline?' // QUEUED':''),false,saved.some(batch=>batch.undo.length))
}
async function undoMutation(){
 const outcomes=await writeActions(async()=>{
  const results=await Promise.allSettled(pool.entries().map(async entry=>({entry,stack:await entry.client.call('get',{store:'settings',key:'undo'})||[]})))
  const latest=results.flatMap(result=>result.value?.stack.length?[result.value]:[])
    .sort((a,b)=>(b.stack.at(-1)[0]?.created||0)-(a.stack.at(-1)[0]?.created||0)||Number(b.entry===activeEntry())-Number(a.entry===activeEntry()))
  if(!latest.length)return
  const group=latest[0].stack.at(-1)[0]?.group
  const batches=group?latest.filter(({stack})=>stack.at(-1)[0]?.group===group):latest.slice(0,1)
  return Promise.allSettled(batches.map(({entry,stack})=>{
    const transactions=stack.at(-1).map(({mailboxKey,created,group,...body})=>({path:'/api/mail/mutate',body,kind:'mutation'}))
    return entry.client.call('queue-batch',{transactions,undoStack:stack.slice(0,-1)})
  }))
 })
 if(!outcomes)return
 wakeReplay();await loadFolder(s.folder,false,true)
 const failure=outcomes.find(result=>result.status==='rejected')
 if(failure)report(failure.reason);else say(s.offline?'UNDO QUEUED LOCALLY':'UNDO QUEUED')
}
async function newDraft(kind) {
  if(s.sending||s.attaching||savingDraft||s.switching||s.changingFrom)return
  if(kind&&(current(s)?.pendingLocation||current(s)?.actionMessages?.some(raw=>raw.pendingLocation))){say('Wait for the pending move before replying to this conversation.');return}
  if(s.draft&&!window.confirm('Replace the open draft? Save it to your mailbox first to keep a copy.'))return
  const conversation=current(s),selected=conversation?.threadMessages?.find(raw=>raw.key===s.threadMessage),m=selected?message(selected,selected.folder):conversation,body=m&&s.bodies[m.id]
  const entry=kind&&m?entryFor(m):activeEntry(),prefs=entry.prefs
  if(s.draft&&entryFor(s.draft)!==entry)await persistDraft()
  if((!s.draft||entryFor(s.draft)!==entry)&&await entry.client.call('get',{store:'drafts',key:'current'})&&!confirm('Replace the local draft in '+entry.mailbox.address+'?'))return
  clearTimeout(draftTimer)
  s.draft={...binding(entry),editedAt:Date.now(),to:'',cc:'',bcc:'',subject:'',body:'',ccVisible:false,from:entry.mailbox.address,attachments:[]}
  if(kind&&m){const envelope=replyRecipients(body||m,[entry.mailbox.address,...(prefs.identities||[]).map(identity=>identity.address)],kind==='reply-all');s.draft.subject=(kind==='forward'?'Fwd: ':'Re: ')+m.subj.replace(/^(re|fwd):\s*/i,'');s.draft.to=kind==='forward'?'':envelope.to.join(', ');s.draft.replyId=kind==='forward'?undefined:m.uid;s.draft.replyFolder=m.folder;s.draft.replyValidity=m.uidValidity;s.draft.replyAll=kind==='reply-all';if(kind==='reply-all'){s.draft.cc=envelope.cc.join(', ');s.draft.ccVisible=true}if(kind==='forward')s.draft.body=`\n\n---------- Forwarded message ----------\nFrom: ${m.from}\nSubject: ${m.subj}\n\n${body?.bodyPlain||m.snip}`}
  const delivered=(body?.to||m?.to||[]).map(raw=>raw.match(/<([^>]+)>/)?.[1]||raw)
  const identity=prefs.identities?.find(identity=>delivered.includes(identity.address))||prefs.identities?.find(identity=>identity.address===entry.mailbox.address)
  if(identity){s.draft.from=identity.address;s.draft.signature=identity.signature||'';if(identity.signature)s.draft.body+='\n\n'+identity.signature}
  s.compose=kind&&kind!=='forward'?'inline':'float';s.overlay=null;s.draftStatus='UNSAVED';await persistDraft();draw();document.getElementById('draft-'+(kind?'body':'to'))?.focus()
}
const addresses=recipients
function composePayload(draft=s.draft,entry=entryFor(draft)){
  return {to:addresses(draft.to),cc:addresses(draft.cc),bcc:addresses(draft.bcc),subject:draft.subject,body:draft.html?safeRichHTML(draft.body):draft.body,from:draft.from||entry.mailbox.address,html:!!draft.html,attachments:draft.attachments||[],replyId:draft.replyId,replyFolder:draft.replyFolder,replyValidity:draft.replyValidity||0,replyAll:draft.replyAll||false,draftId:draft.serverId||draft.draftId||undefined,draftFolder:draft.draftFolder||destination(entry,'drafts'),draftValidity:draft.draftValidity||entry.folderInfo.find(f=>f.role==='drafts')?.uidValidity||0}
}
const base64File=file=>new Promise((resolve,reject)=>{const reader=new FileReader();reader.onload=()=>resolve(reader.result.split(',')[1]);reader.onerror=()=>reject(reader.error);reader.readAsDataURL(file)})
async function attachFiles(files){
  if(!s.draft)return
  const draft=s.draft
  s.draft.attachments=s.draft.attachments||[]
  const total=(s.draft.attachments||[]).reduce((sum,file)=>sum+Math.floor(file.content.length*3/4),0)+[...files].reduce((sum,file)=>sum+file.size,0)
  if(total>10*1024*1024||(s.draft.attachments||[]).length+files.length>30){say('Attachments must total at most 10 MB, with at most 30 files.',true);return}
  s.attaching=true;draw()
  try{for(const file of files){if(/[\\/\r\n\0]/.test(file.name))throw new Error('That filename contains unsupported characters.');const content=await base64File(file);if(s.draft!==draft)return;draft.attachments.push({filename:file.name,mimeType:file.type||'application/octet-stream',content})}await draftChanged();draw()}catch(err){say('Attachment could not be saved: '+errorText(err),true)}finally{s.attaching=false;draw()}
}
async function draftChanged(){
  if(!s.draft)return
  s.draftStatus='UNSAVED';s.draft.editedAt=Date.now();draftRevision++;const draft=s.draft
  clearTimeout(draftTimer);await persistDraft(draft)
  if(s.draft===draft){clearTimeout(draftTimer);draftTimer=setTimeout(saveDraft,DRAFT_SAVE_DELAY)}
}
async function changeFrom(value){
  if(!s.draft||s.sending||s.attaching||savingDraft||s.changingFrom){draw();return}
  const [key,from]=JSON.parse(value),entry=pool.get(key),oldEntry=entryFor(s.draft),oldDraft=s.draft
  if(!entry||!oldEntry)return
  const identity=entry.prefs.identities?.find(identity=>identity.address===from),old=oldDraft.signature||''
  s.changingFrom=true
  try{
    if(entry!==oldEntry&&await entry.client.call('get',{store:'drafts',key:'current'})&&!confirm('Replace the local draft in '+entry.mailbox.address+'?')){document.getElementById('draft-from')?.blur();return}
    if(s.draft!==oldDraft)return
    const draft={...oldDraft,...binding(entry),from,signature:identity?.signature||'',editedAt:Date.now()}
    if(!draft.html){if(old&&draft.body.endsWith(old))draft.body=draft.body.slice(0,-old.length).trimEnd();if(draft.signature)draft.body+='\n\n'+draft.signature}
    if(entry!==oldEntry){
      for(const field of ['replyId','replyFolder','replyValidity','replyAll','serverId','draftId','draftFolder','draftValidity','transactionId'])delete draft[field]
      clearTimeout(draftTimer);await persistDraft(draft);s.draft=draft;await oldEntry.client.call('remove',{store:'drafts',key:'current'})
    }
    s.draft=draft;await draftChanged()
  }finally{s.changingFrom=false;draw()}
}
async function editDraft(){
  const m=current(s),entry=entryFor(m);if(!m||!entry)return
  if(s.draft&&!window.confirm('Replace the open draft? Save it to your mailbox first to keep a copy.'))return
  try{
    clearTimeout(draftTimer);if(s.draft&&entryFor(s.draft)!==entry)await persistDraft()
    const body=await pool.body(entry.mailboxKey,{key:m.bodyKey,folder:m.folder,id:m.uid,validity:m.uidValidity}),files=[]
    for(const file of body.attachments||[]){const blob=await attachmentBlob('/api/mail/attachment?'+new URLSearchParams({folder:m.folder,id:m.uid,validity:m.uidValidity,filename:file.filename}),entry.mailbox);files.push({filename:file.filename,mimeType:file.mimeType||blob.type||'application/octet-stream',content:await base64File(blob)})}
    s.draft={...binding(entry),editedAt:Date.now(),to:(body.to||[]).join(', '),cc:(body.cc||[]).join(', '),bcc:(body.bcc||[]).join(', '),subject:body.subject,body:body.bodyHTML||body.bodyPlain||'',html:!!body.bodyHTML,attachments:files,from:entry.mailbox.address,serverId:m.uid,draftFolder:m.folder,draftValidity:m.uidValidity,ccVisible:!!body.cc?.length||!!body.bcc?.length}
    await persistDraft();s.compose='float';s.draftStatus='SAVED // DRAFTS';draw()
  }catch(err){say('Draft could not be opened: '+errorText(err),true)}
}
async function saveDraft(){
  if(!s.draft||s.sending||savingDraft||s.changingFrom)return
  const draft=s.draft,entry=entryFor(draft),revision=draftRevision
  if(!entry)return
  savingDraft=true;clearTimeout(draftTimer)
  try{
    await persistDraft(draft)
    if(!navigator.onLine){s.draftStatus='SAVED LOCALLY // OFFLINE';draw();return}
    const payload=composePayload(draft,entry);s.draftStatus='SAVING…';draw()
    const result=await requestForMailbox(entry.mailbox,'/api/mail/draft',{method:'POST',body:JSON.stringify(payload)})
    if(s.draft===draft){
      draft.serverId=result.id;draft.draftFolder=result.folder||payload.draftFolder;draft.draftValidity=result.validity||payload.draftValidity;await persistDraft(draft)
      s.draftStatus=result.warning?'SAVED // PREVIOUS COPY REMAINS':revision===draftRevision?'SAVED // DRAFTS':'UNSAVED';draw()
    }else if(draft.sentDuringSave&&result.id){await entry.client.call('queue',{path:'/api/mail/mutate',body:{op:'delete',folder:result.folder||payload.draftFolder,id:result.id,validity:result.validity||payload.draftValidity,permanent:true},kind:'mutation'});wakeReplay()}
  }catch(err){s.draftStatus='SAVE FAILED';report(err)}finally{savingDraft=false;if(s.draft===draft&&revision!==draftRevision)draftTimer=setTimeout(saveDraft,DRAFT_SAVE_DELAY)}
}
async function sendDraft(){
 if(s.draft?.deliveryUncertain&&!confirm('The original delivery is unconfirmed. Check Sent first. Send another copy?'))return
  if(!s.draft||s.sending)return
  if(s.attaching||s.switching||s.changingFrom){say('Wait for the current draft action before sending.');return}
  const entry=entryFor(s.draft)
  if(!entry)return
  if(entry.status.phase==='auth_failed'){say('Relink this mailbox before sending. Your draft remains saved locally.',true);return}
  // A slow draft save must not block sending; saveDraft removes the copy it lands after the send.
  if(savingDraft)s.draft.sentDuringSave=true
  clearTimeout(draftTimer);s.sending=true;draw()
  try{const payload={...composePayload(),...(s.sendAt?{sendAt:s.sendAt}:{}),transactionId:s.draft.transactionId||(s.draft.transactionId=crypto.randomUUID())};await entry.client.call('queue',{path:'/api/mail/outbox',body:payload,kind:'send'});wakeReplay();s.compose=null;s.draft=null;s.sendAt=null;await entry.client.call('remove',{store:'drafts',key:'current'});say(s.offline?'SEND QUEUED LOCALLY // REPLAYS ON RECONNECT':'MESSAGE QUEUED')}
  catch(err){say('Send could not be confirmed. Check Sent before retrying. '+errorText(err),true)}finally{s.sending=false;draw()}
}
async function rebindKey(key){
 const action=s.keyEdit,bindings=keyBindings(s.prefs),error=bindingConflict(action,key,bindings)
 if(error){say(error,true);return}
 const old={keyPreset:s.prefs.keyPreset,keymap:s.prefs.keymap},patch={keyPreset:'custom',keymap:{...bindings,[action]:key}}
 Object.assign(s.prefs,patch);s.keyEdit=null;draw()
 try{await request('/api/mail/preferences',{method:'PATCH',body:JSON.stringify(patch)})}catch(err){Object.assign(s.prefs,old);say('Shortcut could not be saved. '+errorText(err),true)}
}
async function act(action){
  if(s.leaving||s.busy)return
  if(action.startsWith('switch-mailbox:')){await switchMailbox(action.slice(15));return}
  if(action.startsWith('relink:')){const entry=pool.forAddress(action.slice(7));if(entry)openLink('relink',entry.mailbox);draw();return}
  if(action.startsWith('unlink:')){await unlinkMailbox(pool.forAddress(action.slice(7))?.mailbox);return}
  if(action.startsWith('refresh-mailbox:')){const entry=pool.forAddress(action.slice(16));if(entry){await pool.refresh(entry.mailboxKey);await loadFolders();say('RESYNC REQUESTED // '+entry.mailbox.address)}return}
  if(action.startsWith('settings-mailbox:')){
    const entry=pool.forAddress(action.slice(17));if(!entry||entry===settingsEntry()||s.ruleSaving)return
    s.settingsMailbox=entry.mailbox.address;s.identityForm=null;s.identitySuggestions=[];s.ruleEditor=null;s.rulesStatus=null;s.overlay=null;draw();await loadSettings(s.tab);return
  }
  if(!action.startsWith('edit-key:'))s.keyEdit=null
  if(action.startsWith('restore-send:')||action.startsWith('cancel-send:')){
    const restoring=action.startsWith('restore-'),id=action.slice(restoring?13:12),job=(s.outbox||[]).find(job=>job.actionId===id)||(s.toast?.sendJob?.actionId===id?s.toast.sendJob:null),entry=job&&entryFor(job)
    if(!job||!entry||!await canRestoreDraft(entry))return
    const draft=await requestForMailbox(entry.mailbox,'/api/mail/outbox/'+encodeURIComponent(job.id)+(restoring?'/restore':''),{method:restoring?'POST':'DELETE',body:'{}'})
    await restoreDraft(restoring?{...draft,deliveryUncertain:true}:draft,entry);s.compose='float';s.overlay=null;await loadOutbox();say(restoring?'DRAFT RESTORED // CHECK SENT BEFORE SENDING':'SEND CANCELLED // DRAFT RESTORED',restoring);return
  }
  if(action.startsWith('dismiss-operation:')||action.startsWith('restore-operation:')){
    const tx=s.localOperations?.find(tx=>tx.id===action.slice(18)),entry=tx&&entryFor(tx)
    if(!entry)return
    if(action.startsWith('restore-')){if(!await canRestoreDraft(entry))return;await restoreDraft(tx.body,entry);s.compose='float';s.overlay=null}
    await entry.client.call('discard-rejected',{id:tx.id});await loadOperations();return
  }
  if(action.startsWith('retry-rename:')||action.startsWith('cancel-rename:')){
    const cancel=action.startsWith('cancel-'),op=s.renames?.find(op=>op.actionId===action.slice(cancel?14:13));if(!op)return
    try{await requestForMailbox(mailboxFor(op),'/api/mail/operations/'+encodeURIComponent(op.id)+'/'+(cancel?'cancel':'retry'),{method:'POST',body:'{}'});await loadOperations();say(cancel?'RENAME CANCELLED':'RENAME RECOVERY QUEUED')}catch(err){say('Rename already changed. Refresh and retry recovery.',true)}return
  }
  if(action.startsWith('edit-rule:')){editRule(Number(action.slice(10)));return}
  if(action.startsWith('toggle-rule:')){const index=Number(action.slice(12));await savePreference('rules',settingPrefs().rules.map((rule,i)=>i===index?{...rule,enabled:!rule.enabled}:rule));return}
  if(action.startsWith('rule-remove-condition:')||action.startsWith('rule-remove-action:')){const condition=action.startsWith('rule-remove-condition:'),index=Number(action.slice(condition?22:19));s.ruleEditor[condition?'conditions':'actions'].splice(index,1);queueRulePreview();draw();return}
  if(action.startsWith('retry-rule:')){try{await settingsRequest('/api/mail/rules/jobs/'+encodeURIComponent(action.slice(11))+'/retry',{method:'POST',body:'{}'});await loadRules()}catch(err){say(errorText(err),true)}return}
  if(action.startsWith('disable-push:')){await disablePush(action.slice(13));return}
  if(action.startsWith('suggest-identity:')){s.identityIndex=-1;s.identityForm={address:action.slice(17),name:'',signature:''};draw();return}
  if(action.startsWith('edit-identity:')){const index=Number(action.slice(14));s.identityIndex=index>=0?index:-1;s.identityForm=index>=0?{...settingPrefs().identities[index]}:{address:index===-2?settingsEntry().mailbox.address:'',name:'',signature:''};draw();return}
  if(action.startsWith('remove-identity:')){if(!window.confirm('Remove this sender identity?'))return;await savePreference('identities',settingPrefs().identities.filter((_,index)=>index!==Number(action.slice(16))));return}
  if(action.startsWith('revoke-client:')){if(!window.confirm('Revoke this MCP client’s access?'))return;try{await request('/api/clients/'+encodeURIComponent(action.slice(14)),{method:'DELETE'});await loadSettings('agents');say('CLIENT ACCESS REVOKED')}catch(err){say(errorText(err),true)}return}
  if(action.startsWith('undo-activity:')){const change=s.agentChanges?.find(change=>change.actionId===action.slice(14));if(!change||!mailboxFor(change))return;try{await requestForMailbox(mailboxFor(change),'/api/mail/activity/'+change.syncId+'/undo',{method:'POST',body:'{}'});await loadSettings('agents');say('AGENT CHANGE UNDONE')}catch(err){say(errorText(err),true)}return}
  if(action.startsWith('edit-key:')){s.keyEdit=action.slice(9);draw();return}
  if(action.startsWith('toggle-original:')){const key=action.slice(16),on=s.originals?.includes(key);s.originals=on?s.originals.filter(id=>id!==key):[...(s.originals||[]),key];draw();if(!on&&(entryFor(s.bodies[key])?.prefs||s.prefs).remoteContent!=='original'&&s.bodies[key]?.remoteImages?.length&&!s.bodies[key].remoteAttempted)loadRemote(key);return}
  if(action.startsWith('manage-folder:')){s.managedFolder=s.renameFolder=action.slice(14);s.overlay='folder-settings';draw();return}
  if(action.startsWith('win:')){const [,w,op]=action.split(':');setWin(w,op);draw();return}
  if(action.startsWith('go:')){s.view='mail';s.search='';s.q='';pool.cancelSearch().catch(()=>{});s.overlay=null;s.filter='all';await loadFolder(action.slice(3));return}
  if(action.startsWith('settings:')){s.view='settings';s.tab=action.slice(9);s.overlay=null;draw();loadSettings(s.tab);return}
  const m=current(s)
  switch(action){
    case'retry-start':await start();return
    case'refresh':s.view='mail';await pool.refresh(s.scope);await loadFolders();return
    case'enter-inbox':s.enteredInbox=true;s.view='mail';draw();loadBody();return
    case'load-more':if(!s.loading)await loadFolder(s.folder,true);return
    case'retry-body':loadBody(true);return
    case'expand-thread':{const thread=current(s)?.threadMessages||[];s.expandedThread=s.expandedThread===m.threadId?null:m.threadId;draw();if(s.expandedThread)for(const raw of thread)loadBody(false,message(raw,raw.folder));return}
    case'thread-next':case'thread-prev':{
      const thread=m?.threadMessages||[];if(!thread.length)return
      const old=thread.findIndex(raw=>raw.key===s.threadMessage),index=Math.max(0,Math.min(thread.length-1,(old<0?thread.length-1:old)+(action==='thread-next'?1:-1))),raw=thread[index]
      s.threadMessage=raw.key;s.openMessages=[...new Set([...(s.openMessages||[]),raw.key])];draw();root.querySelector(`[data-thread-key="${CSS.escape(raw.key)}"]`)?.scrollIntoView({block:'nearest'});loadBody(false,message(raw,raw.folder));return
    }
    case'next':case'prev':s.cur=Math.max(0,Math.min(visible(s).length-1,s.cur+(action==='next'?1:-1)));s.bodyError='';revealRow(visible(s),s);if(s.overlay||s.compose||pointerBusy||!paintSelection(root,s))draw();loadBody();await markOpenedRead();return
    case'open':if(m?.f==='drafts'){await editDraft();return}s.focus='reader';s.mobilePane='reader';s.picked=[];await markOpenedRead();break
    case'edit-draft':await editDraft();return
    case'back':s.focus='list';s.mobilePane='list';break
    case'archive':case'trash':case'junk':await mutate('move',{targetRole:action});return
    case'read':case'unread':await mutate('read',{read:action==='read'},m=>({read:!m.un}));return
    case'flag':await mutate('flag',{color:m?.fl?'':'red'},m=>({color:m.fl||''}));return
    case'select-all':s.picked=visible(s).map(mail=>mail.id);break
    case'select-none':s.picked=[];break
    case'select-unread':s.picked=visible(s).filter(mail=>mail.un).map(mail=>mail.id);break
    case'filter-files':s.filter='att';s.cur=0;draw();loadFolder(s.folder,false,true);return
    case'extend-next':case'extend-prev':{const rows=visible(s),next=Math.max(0,Math.min(rows.length-1,s.cur+(action==='extend-next'?1:-1)));s.picked=[...new Set([...s.picked,rows[s.cur]?.id,rows[next]?.id].filter(Boolean))];s.cur=next;revealRow(rows,s);draw();loadBody();return}
    case'select':if(m)s.picked=s.picked.includes(m.id)?s.picked.filter(id=>id!==m.id):[...s.picked,m.id];break
    case'undo':await undoMutation();return
    case'compose':if(!s.draft)await newDraft();else{s.compose='float';draw()}return
    case'reply':case'reply-all':case'forward':await newDraft(action);return
    case'restore-compose':s.compose='float';break
    case'min-compose':s.compose=null;break
    case'full-compose':s.compose=s.compose==='full'?'float':'full';break
    case'discard-draft':if(window.confirm('Discard this draft?')){clearTimeout(draftTimer);if(savingDraft||s.changingFrom){say('Wait for the current draft action to finish.');return}const payload=composePayload(),client=clientFor(s.draft);if(payload.draftId)await client.call('queue',{path:'/api/mail/mutate',body:{op:'delete',folder:payload.draftFolder,id:payload.draftId,validity:payload.draftValidity,permanent:true},kind:'mutation'});s.compose=null;s.draft=null;await client?.call('remove',{store:'drafts',key:'current'})}break
    case'attach':document.getElementById('attachment-input')?.click();return
    case'format':if(!s.draft.html){s.draft.html=true;s.draft.body='<p>'+esc(s.draft.body||'').replace(/\n/g,'<br>')+'</p>'}s.formatting=!s.formatting;draw();return
    case'toggle-cc':s.draft.ccVisible=true;break
    case'save-draft':await saveDraft();return
    case'send':await sendDraft();return
    case'palette':s.overlay='palette';s.pal='';s.palI=0;break
    case'help':s.overlay=s.overlay==='help'?null:'help';break
    case'search':s.view='mail';s.mobilePane='list';s.overlay='search';s.q=s.search;break
    case'search-retry':await pool.remoteSearch(s.scope,s.search,true);return
    case'clear-search':s.overlay=null;searchMail('');return
    case'move':if(!m)return;s.overlay='move';s.pickI=0;s.pickQuery='';break
    case'flagc':s.overlay='flag';s.pickI=0;break
    case'new-folder':if(s.scope===ALL_MAILBOXES)return;s.overlay='new-folder';s.folderName='';break
    case'delete-folder':{if(s.folderBusy)return;const folder=s.managedFolder;if(!window.confirm(`Delete the empty folder “${folder}”?`))return;s.folderBusy=true;draw();try{await request('/api/mail/mutate',{method:'POST',body:JSON.stringify({op:'deleteFolder',folder,validity:s.folderInfo?.find(info=>info.name===folder)?.uidValidity})});s.overlay=null;if(s.folder===folder)await loadFolder('inbox');await loadFolders();say('FOLDER DELETED')}catch(err){say('Folder could not be deleted. Empty it first, then try again.',true)}finally{s.folderBusy=false;draw()}return}
    case'close-overlay':s.overlay=null;break
    case'preview-prev':case'preview-next':await previewAttachment(s.preview.index+(action==='preview-prev'?-1:1));return
    case'preview-page-prev':case'preview-page-next':await previewPDFPage(s.preview.page+(action==='preview-page-prev'?-1:1));return
    case'preview-download':{const file=s.preview?.files[s.preview.index];if(file)try{await downloadAttachment(file.href,file.filename,mailboxFor(file))}catch(err){say(errorText(err),true)}return}
    case'install':if(s.installEvent){await s.installEvent.prompt();s.installEvent=null}else say('Use your browser’s Install app or Add to Home Screen action.');return
    case'outbox':s.overlay='outbox';await loadOutbox();break
    case'operations':s.overlay='operations';await loadOperations();break
    case'retry-operations':await pool.retry(s.scope);await loadOperations();break
    case'refresh-operations':await loadOperations();break
    case'schedule-send':s.overlay='schedule-send';break
    case'snooze':if(!m)return;s.overlay='snooze';s.pickI=0;break
    case'unsnooze':await mutate('unsnooze');return
    case'settings':s.view='settings';s.tab='account';s.overlay=null;loadSettings(s.tab);break
    case'rule-from-message':if(!m)return;s.settingsMailbox=m.mailbox;s.view='settings';s.tab='rules';s.overlay=null;editRule(-1);s.ruleEditor.conditions=[{field:'from',match:'equals',value:m.em}];draw();queueRulePreview();return
    case'close-identity':s.identityForm=null;break
    case'revoke-sessions':try{await request('/api/sessions',{method:'DELETE'});await loadSettings('account');say('OTHER BROWSERS SIGNED OUT')}catch(err){say(errorText(err),true)}return
    case'mail':s.view='mail';s.mobilePane='list';break
    case'relink':openLink('relink',s.account.mailbox);break
    case'dismiss-auth':s.dismissedAuth=s.perMailbox.find(box=>box.phase==='auth_failed'&&(s.scope===ALL_MAILBOXES||box.mailbox.address===s.scope))?.mailboxKey;break
    case'add-mailbox':openLink('add');break
    case'cancel-link':s.view='settings';s.tab='account';s.linkError='';loadSettings(s.tab);break
    case'theme':await savePreference('theme',s.theme==='light'?'dark':'light');return
    case'signal':await savePreference('signal',!s.signal);return
    case'copy-mcp':try{await navigator.clipboard.writeText('https://mail.microapps.space/mcp');say('MCP URL COPIED')}catch{say('Copy this URL: https://mail.microapps.space/mcp',true)}return
    case'new-rule':editRule(-1);return
    case'close-rule':clearTimeout(rulePreviewTimer);s.ruleEditor=null;break
    case'rule-add-condition':s.ruleEditor.conditions.push({field:'subject',match:'contains',value:''});queueRulePreview();break
    case'rule-add-action':s.ruleEditor.actions.push({action:'read',target:''});queueRulePreview();break
    case'rule-preview':await previewRule();return
    case'refresh-rules':await loadRules();return
    case'delete-rule':if(!confirm('Delete this rule?'))return;if(await savePreference('rules',settingPrefs().rules.filter(rule=>rule.id!==s.ruleEditor.id))){s.ruleEditor=null;draw()}return
    case'enable-push':await enablePush();return
    case'quiet-hours':s.quietStart=settingPrefs().quietStart;s.quietEnd=settingPrefs().quietEnd;s.overlay='quiet-hours';break
    case'clear-cache':await Promise.all(pool.resolveTargets(s.scope).map(entry=>entry.client.call('clear-bodies')));say('BODY CACHE CLEARED');return
    case'toggle-tracking':await savePreference('stripTracking',!s.prefs.stripTracking);return
    case'manage-senders':s.allowedSendersText=(s.prefs.allowedSenders||[]).join('\n');s.overlay='allowed-senders';break
    case'unsubscribe':s.unsubscribe={header:m.unsubscribe,from:m.who};s.overlay='unsubscribe';break
    case'logout':await logout();return
  }
  draw()
}
root.addEventListener('submit',async e=>{
  e.preventDefault()
  if(e.target.id==='rule-form'){await saveRule();return}
  if(e.target.id==='quiet-hours-form'){const patch={quietStart:s.quietStart,quietEnd:s.quietEnd};try{await settingsRequest('/api/mail/preferences',{method:'PATCH',body:JSON.stringify(patch)});Object.assign(settingPrefs(),patch);s.overlay=null;draw()}catch(err){say(errorText(err),true)}return}
  if(e.target.id==='allowed-senders-form'){const senders=new FormData(e.target).get('senders').split(/[\n,;]/).map(value=>value.trim().toLowerCase()).filter(Boolean);if(await savePreference('allowedSenders',[...new Set(senders)])){s.overlay=null;draw()}return}
  if(e.target.id==='link-form'){await linkAccount(e.target);return}
  if(e.target.id==='compose-form')await sendDraft()
  if(e.target.id==='schedule-form'){const time=new Date(new FormData(e.target).get('send-at'));if(!Number.isFinite(+time)||time<=new Date()){say('Choose a future send time.',true);return}s.sendAt=time.toISOString();s.overlay=null;await sendDraft()}
  if(e.target.id==='snooze-form'){const time=new Date(new FormData(e.target).get('snooze-at'));if(!Number.isFinite(+time)||time<=new Date()){say('Choose a future snooze time.',true);return}await mutate('snooze',{until:time.toISOString()})}
  if(e.target.id==='identity-form'){
    const data=new FormData(e.target),identity={address:data.get('identity-address').trim().toLowerCase(),name:data.get('identity-name').trim(),signature:data.get('identity-signature')},identities=[...settingPrefs().identities||[]]
    if(s.identityIndex>=0)identities[s.identityIndex]=identity;else identities.push(identity)
    s.identityForm=null;await savePreference('identities',identities)
  }
  if(e.target.id==='folder-form'){
    if(s.folderBusy)return
    const name=new FormData(e.target).get('folder-name').trim()
    s.folderBusy=true;draw();try{await request('/api/mail/mutate',{method:'POST',body:JSON.stringify({op:'createFolder',folder:name})});s.overlay=null;await loadFolders();say('FOLDER CREATED')}catch(err){say(errorText(err),true)}finally{s.folderBusy=false;draw()}
  }
  if(e.target.id==='rename-folder-form'){
    if(s.folderBusy)return
    const folder=s.managedFolder,target=new FormData(e.target).get('rename-folder').trim(),delimiter=s.folderInfo?.find(info=>info.name===folder)?.delimiter||'/'
    if(target===folder){s.overlay=null;draw();return}
    s.folderBusy=true;draw();try{await request('/api/mail/mutate',{method:'POST',body:JSON.stringify({op:'renameFolder',folder,target,validity:s.folderInfo?.find(info=>info.name===folder)?.uidValidity})});s.overlay=null;await activeClient().call('remap-folder',{from:folder,to:target,delimiter});await pool.refresh(s.scope);await loadFolders();say('FOLDER RENAMED')}catch(err){say('Folder could not be renamed. '+errorText(err),true)}finally{s.folderBusy=false;draw()}
  }
})
root.addEventListener('input',e=>{
  const el=e.target
  if(el.id==='mailbox-email')s.linkEmail=el.value
  if(el.id==='sq'){searchMail(el.value)}
  if(el.id==='pq'){s.pal=el.value;s.palI=0;draw()}
  if(el.id==='pick-query'){s.pickQuery=el.value;s.pickI=0;draw()}
  if(el.id==='folder-name')s.folderName=el.value
  if(el.id==='rename-folder')s.renameFolder=el.value
  if(el.id==='snooze-at')s.snoozeAt=el.value
  if(el.dataset.ruleField&&s.ruleEditor){s.ruleEditor[el.dataset.ruleGroup][Number(el.dataset.ruleIndex)][el.dataset.ruleField]=el.value;queueRulePreview()}
  if(el.name==='quietStart'||el.name==='quietEnd')s[el.name]=el.value
  if(el.id==='allowed-senders')s.allowedSendersText=el.value
  if(el.name==='send-at')s.scheduleAt=el.value
  if(el.name?.startsWith('identity-'))s.identityForm[el.name.slice(9)]=el.value
  if(s.draft&&el.id.startsWith('draft-')&&el.id!=='draft-from'){s.draft[el.name||el.dataset.field]=el.isContentEditable?el.innerHTML:el.value;draftChanged().catch(err=>say('Draft could not be saved locally: '+errorText(err),true));if(['to','cc','bcc'].includes(el.name)){const text=el.value,token=text.split(/[,;]+/).at(-1).trim();pool.contacts(s.draft.mailboxKey,token).then(contacts=>{if(s.draft?.[el.name]!==text)return;s.contacts=contacts.map(value=>text.slice(0,text.length-text.split(/[,;]+/).at(-1).length)+value);draw()}).catch(()=>{})}}
})
root.addEventListener('paste',e=>{if(e.target.closest('[contenteditable]')){e.preventDefault();document.execCommand('insertText',false,e.clipboardData.getData('text/plain'))}})
root.addEventListener('change',e=>{
  if(e.target.id==='mailbox-provider'){s.linkProvider=e.target.value;s.linkError='';e.target.form.elements.namedItem('mailbox-password').value='';draw();return}
  if(e.target.id==='rule-apply'){s.ruleApply=e.target.checked;draw();return}
  if(e.target.matches('select[data-rule-field]')&&s.ruleEditor){const el=e.target,entry=s.ruleEditor[el.dataset.ruleGroup][Number(el.dataset.ruleIndex)];entry[el.dataset.ruleField]=el.value;if(el.dataset.ruleField==='action')entry.target=el.value==='flag'?'red':'';queueRulePreview();draw();return}
  if(e.target.id==='allowed-senders'){s.allowedSendersText=e.target.value;return}
  if(e.target.id==='attachment-input'){attachFiles(e.target.files);return}
  if(e.target.id==='draft-from'){changeFrom(e.target.value).catch(report);return}
  if(e.target.id==='mobile-mailbox'){switchMailbox(e.target.value).catch(report);return}
  if(e.target.id==='mobile-folder')act('go:'+e.target.value).catch(report)
})
root.addEventListener('pointerdown',()=>{pointerBusy=true})
const finishPointer=()=>setTimeout(()=>{pointerBusy=false;if(drawPending){drawPending=false;draw()}},0)
for(const event of ['pointerup','pointercancel','dragend','blur'])window.addEventListener(event,finishPointer,true)
root.addEventListener('click',e=>{
  pointerBusy=false
  if(s.menu){const item=e.target.closest('[data-menu]'),menu=s.menu;s.menu=null;draw();if(item)runMenu(item.dataset.menu,menu);return}
  if(Date.now()<s.suppressClickUntil){e.preventDefault();return}
  const searchChip=e.target.closest('[data-search-remove]');if(searchChip){const tokens=searchTokens(s.search);tokens.splice(Number(searchChip.dataset.searchRemove),1);searchMail(tokens.join(' '));return}
  const remote=e.target.closest('[data-remote]');if(remote){loadRemote(remote.dataset.remote);return}
  const attachment=e.target.closest('[data-attachment]');if(attachment){e.preventDefault();const links=[...attachment.closest('.files').querySelectorAll('[data-attachment]')].map(link=>({href:link.getAttribute('href'),filename:link.dataset.attachment,mailboxKey:link.dataset.mailboxKey}));previewAttachment(links.findIndex(link=>link.href===attachment.getAttribute('href')),links);return}
  const snooze=e.target.closest('[data-snooze]');if(snooze){chooseSnooze(snooze.dataset.snooze);return}
  const manageFolder=e.target.closest('[data-manage-folder]');if(manageFolder){s.managedFolder=manageFolder.dataset.manageFolder;s.renameFolder=s.managedFolder;s.overlay='folder-settings';draw();return}
  const actionMessage=e.target.closest('[data-message-index]');if(actionMessage)s.cur=Number(actionMessage.dataset.messageIndex)
  const remove=e.target.closest('[data-remove-file]');if(remove){s.draft.attachments.splice(Number(remove.dataset.removeFile),1);draftChanged().catch(err=>say(errorText(err),true));draw();return}
  const format=e.target.closest('[data-format]');if(format){const editor=document.getElementById('draft-body');editor?.focus();if(format.dataset.format==='createLink'){const url=window.prompt('Link URL');if(url&&!/^(https?:\/\/|mailto:)/i.test(url)){say('Use an https, http or mailto link.',true);return}if(url)document.execCommand('createLink',false,url)}else document.execCommand(format.dataset.format);s.draft.body=editor.innerHTML;draftChanged().catch(err=>say(errorText(err),true));return}
  if(s.authMin&&e.target.closest('.auth-window .wt')&&!e.target.closest('[data-ctl-a]')){s.authMin=false;draw();return}
  const row=e.target.closest('.row')
  if(row){s.cur=Number(row.dataset.i);s.bodyError='';if(e.target.closest('.mk')){act('select');return}}
  const thread=e.target.closest('[data-thread-message]');if(thread){const raw=current(s)?.threadMessages?.find(m=>m.key===thread.dataset.threadMessage);if(raw){s.openMessages=s.openMessages||[];s.openMessages=s.openMessages.includes(raw.key)?s.openMessages.filter(key=>key!==raw.key):[...s.openMessages,raw.key];draw();loadBody(false,message(raw,raw.folder))}return}
  const ctl=e.target.closest('[data-ctl-a]')
  if(ctl){const [op,w]=ctl.dataset.ctlA.split('-');if(w==='auth'){if(op==='max'){s.authMax=!s.authMax;s.authMin=false}else{s.authMin=true}draw();return}if(w==='compose'){act(op==='max'?'full-compose':op==='close'?'discard-draft':'min-compose');return}if(WINS.includes(w)){if(s.desktop&&s.view==='mail')setWin(w,{min:'docked',max:'max',close:'collapse'}[op]);else if(w==='reader'){if(op==='close')s.cur=-1;else if(op==='min')s.mobilePane='list'}}if(w==='settings')s.view='mail';if(w==='preview'){s.overlay=null}draw();return}
  const a=e.target.closest('[data-a]');if(a){act(a.dataset.a).catch(err=>say(errorText(err),true));return}
  const desk=e.target.closest('[data-desk]');if(desk){if(e.detail!==1){if(desk.dataset.desk==='go:inbox')setWin('list','tiled');act(desk.dataset.desk).catch(err=>say(errorText(err),true))}return}
  const folder=e.target.closest('[data-f]');if(folder){act('go:'+folder.dataset.f);return}
  const tab=e.target.closest('[data-tab]');if(tab){s.keyEdit=null;s.tab=tab.dataset.tab;draw();loadSettings(s.tab);return}
  const filter=e.target.closest('[data-filter]');if(filter){s.filter=filter.dataset.filter;s.cur=0;draw();loadFolder(s.folder,false,true);return}
  const theme=e.target.closest('[data-theme-value]');if(theme){savePreference('theme',theme.dataset.themeValue);return}
  const pref=e.target.closest('[data-pref]');if(pref){s.keyEdit=null;let value=pref.dataset.value;if(value==='toggle')value=!s.prefs[pref.dataset.pref];if(pref.dataset.pref==='undoSeconds')value=Number(value);savePreference(pref.dataset.pref,value);return}
  const pick=e.target.closest('[data-pick]');if(pick){choose(pick.dataset.pick);return}
  if(row){s.focus='list';s.mobilePane='reader';s.picked=[];draw();loadBody();markOpenedRead().catch(err=>say(errorText(err),true))}
})
function prepareBodyHTML(body){
 if(!body.bodyHTML)return
 const template=document.createElement('template');template.innerHTML=body.bodyHTML
 for(const image of template.content.querySelectorAll('img')){
  image.removeAttribute('srcset')
  const id=image.getAttribute('data-remote-id'),source=image.getAttribute('src')||''
  if(id!==null){const loaded=body.loadedImages?.[id];if(loaded)image.src=loaded;else image.removeAttribute('src')}
  else if(!/^data:image\/(png|jpeg|gif|webp);/i.test(source))image.removeAttribute('src')
 }
 body.displayHTML=template.innerHTML
}
async function loadRemoteAutomatically(){
 const mail=current(s);if(!mail)return
 for(const m of mail.threadMessages?.map(raw=>message(raw,raw.folder))||[mail]){
  const body=s.bodies[m.id],prefs=entryFor(m)?.prefs||{}
  if(body?.remoteImages?.length&&!body.remoteLoading&&!body.remoteAttempted&&(['proxy','original'].includes(prefs.remoteContent)||prefs.allowedSenders?.some(sender=>sender.toLowerCase()===m.em.toLowerCase())))loadRemote(m.id)
 }
}
async function loadRemote(key){
 const body=s.bodies[key];if(!body||body.remoteLoading)return
 body.remoteLoading=true;body.remoteAttempted=true;body.remoteError='';body.loadedImages=body.loadedImages||{};draw()
 try{
  let bytes=Object.values(body.loadedImages).reduce((sum,data)=>sum+data.length*3/4,0),failures=0
  for(const image of body.remoteImages||[]){
   if(s.bodies[key]!==body)return
   if(body.loadedImages[image.id])continue
   try{const blob=await proxyImage(image.url,mailboxFor(body));if(s.bodies[key]!==body)return
   if(bytes+blob.size>40*1024*1024){body.remoteError='Remote images exceed the 40 MB message limit.';break}
   bytes+=blob.size;body.loadedImages[image.id]='data:'+blob.type+';base64,'+await base64File(blob)}catch{failures++}
  }
  if(failures)body.remoteError=`${failures} remote image${failures===1?'':'s'} could not be loaded. Retry to try again.`
 }catch(err){body.remoteError=errorText(err)}finally{body.remoteLoading=false;prepareBodyHTML(body);draw()}
}
async function previewAttachment(index,files=s.preview?.files){
 if(!files||index<0||index>=files.length)return
 if(s.preview?.url)URL.revokeObjectURL(s.preview.url)
  s.preview?.pdf?.destroy().catch(()=>{})
 const p=s.preview={files,index,loading:true};s.overlay='preview';draw()
 try{
  const blob=await attachmentBlob(files[index].href+'&preview=1',mailboxFor(files[index]))
  if(s.preview!==p)return
  p.mime=blob.type.split(';')[0];p.size=blob.size
  if(/^image\/(png|jpeg|gif|webp)$/.test(p.mime))p.url=URL.createObjectURL(blob)
  else if(p.mime==='application/pdf'){
    const {openPDF}=await import('./pdf-preview.js');p.pdf=await openPDF(blob)
    if(s.preview!==p){await p.pdf.destroy();return}
    p.page=1;const rendered=await p.pdf.render(1);p.url=rendered.url;p.pdfText=rendered.text
  }
  else if(p.mime==='text/plain')p.text=await blob.text()
 }catch(err){p.error=errorText(err)}finally{if(s.preview===p){p.loading=false;draw()}}
}
async function previewPDFPage(number){
 const p=s.preview;if(!p?.pdf||p.loading||number<1||number>p.pdf.pages)return
 p.loading=true;draw()
 try{const rendered=await p.pdf.render(number);if(s.preview===p){p.page=number;p.url=rendered.url;p.pdfText=rendered.text}}
 catch(err){if(s.preview===p)p.error=errorText(err)}finally{if(s.preview===p){p.loading=false;draw()}}
}
async function choose(value){const overlay=s.overlay;s.overlay=null;if(overlay==='flag')await mutate('flag',{color:value},m=>({color:m.fl||''}));else{const entry=entryFor(current(s)),folder=entry?.folderInfo.find(folder=>folder.name===value),name=folder?.role||role(value);await mutate('move',SYSTEM_FOLDERS.some(([key])=>key===name)?{targetRole:name}:{target:value})}}
async function chooseSnooze(key){const option=snoozeOptions().find(option=>option.key===key);if(!option)return;if(key==='custom'){s.overlay='snooze-date';draw();return}await mutate('snooze',{until:option.date?.toISOString()||null})}
window.addEventListener('keydown',e=>{
 if(s.leaving||!s.account?.connected||s.view==='link')return
 if(s.menu){const items=[...root.querySelectorAll('.ctx button')],i=items.indexOf(document.activeElement);if(e.key==='Escape'||e.key==='Tab'){e.preventDefault();s.menu=null;draw()}else if(e.key==='ArrowDown'||e.key==='ArrowUp'){e.preventDefault();items[(i+(e.key==='ArrowDown'?1:items.length-1))%items.length]?.focus()}return}
 if(e.key==='ContextMenu'||e.shiftKey&&e.key==='F10'){const el=document.activeElement?.closest?.('[data-f],[data-attachment],.row')||root.querySelector(`.row[data-i="${s.cur}"]`),menu=el&&menuFor(el);if(menu){e.preventDefault();const r=el.getBoundingClientRect();openMenu(menu,r.left+12,r.bottom)}return}
 if(e.key==='Tab'){
  const dialog=root.querySelector('[role="dialog"][aria-modal="true"]')
  if(dialog){const controls=[...dialog.querySelectorAll('button:not(:disabled),input:not(:disabled),textarea:not(:disabled),select:not(:disabled),a[href],[tabindex="0"]')].filter(el=>el.getClientRects().length),first=controls[0],last=controls.at(-1);if(!first){e.preventDefault();dialog.focus();return}if(e.shiftKey&&(!dialog.contains(document.activeElement)||document.activeElement===first)||!e.shiftKey&&(!dialog.contains(document.activeElement)||document.activeElement===last)){e.preventDefault();(e.shiftKey?last:first).focus();return}}
 }
 const key=e.key,meta=e.metaKey||e.ctrlKey,typing=e.target.matches('input,textarea,select,[contenteditable="true"]'),stroke=keyStroke(e),bindings=keyBindings(s.prefs)
 if(s.keyEdit){if(key==='Escape'){e.preventDefault();s.keyEdit=null;draw();return}if(stroke){e.preventDefault();rebindKey(stroke)}return}
 if(stroke===bindings.settings){e.preventDefault();act('settings');return}
 if(s.compose&&stroke===bindings.send){e.preventDefault();sendDraft();return}
 if(s.compose&&stroke===bindings['full-compose']){e.preventDefault();act('full-compose');return}
 if(stroke===bindings.palette&&(!typing||meta)&&s.overlay!=='palette'){e.preventDefault();act('palette');return}
 if(key==='Escape'){e.preventDefault();if(s.overlay){s.overlay=null}else if(s.compose){s.compose=null}else if(s.view==='settings'){s.view='mail'}else if(s.picked.length){s.picked=[]}else if(s.search){searchMail('')}else{s.mobilePane='list';s.wins=unmax(s.wins);saveWins(s)}draw();return}
  if(s.overlay==='preview'){if(key==='ArrowLeft'||key==='ArrowRight'||key==='d'){e.preventDefault();act(key==='d'?'preview-download':key==='ArrowLeft'?'preview-prev':'preview-next')}return}
  if(s.overlay==='palette'){
    const options=paletteItems(s)
    if(key==='ArrowDown'||key==='ArrowUp'){e.preventDefault();s.palI=options.length?(s.palI+(key==='ArrowDown'?1:-1)+options.length)%options.length:0;draw()}
    if(key==='Enter'){e.preventDefault();const command=options[s.palI];s.overlay=null;if(command)act(command[1]);else{searchMail(s.pal)}}return
  }
  if(s.overlay==='move'||s.overlay==='flag'||s.overlay==='snooze'){
    const options=s.overlay==='snooze'?snoozeOptions().map(option=>option.key):s.overlay==='flag'?COLORS:s.moveFolders.filter(f=>f.toLowerCase().includes(s.pickQuery.toLowerCase()))
    if(key==='ArrowDown'||key==='ArrowUp'){e.preventDefault();s.pickI=options.length?(s.pickI+(key==='ArrowDown'?1:-1)+options.length)%options.length:0;draw()}
    if(key==='Enter'||!typing&&/^[1-9]$/.test(key)){e.preventDefault();const value=options[key==='Enter'?s.pickI:Number(key)-1];if(value){if(s.overlay==='snooze')chooseSnooze(value);else choose(value)}}return
  }
  if(typing){if(e.target.id==='sq'&&key==='Enter'){e.preventDefault();s.overlay=null;draw()}return}
 if(s.overlay||s.compose||!stroke||key==='Enter'&&e.target.closest('[data-desk]'))return // let the focused desktop icon's own click open it
 const sequence=s.chord?s.chord+' '+stroke:stroke,action=Object.entries(bindings).find(([action,value])=>!['send','full-compose','min-compose'].includes(action)&&value===sequence)?.[0]
 if(action){if(s.view!=='mail'&&!['help','palette','search','settings'].includes(action))return;e.preventDefault();clearTimeout(chordTimer);s.chord=null;act(action).catch(err=>say(errorText(err),true));return}
 if(Object.values(bindings).some(binding=>binding.startsWith(sequence+' '))&&s.view==='mail'){e.preventDefault();s.chord=sequence;draw();clearTimeout(chordTimer);chordTimer=setTimeout(()=>{s.chord=null;draw()},900);return}
 if(s.chord){s.chord=null;draw();return}
 if(s.view==='mail'&&!meta&&(key==='ArrowDown'||key==='ArrowUp')){e.preventDefault();act(key==='ArrowDown'?'next':'prev')}

})
// Dragging a title bar floats the window and the corner grip resizes it; drawing is deferred while the pointer is down, so moves write style directly and commit on release.
root.addEventListener('pointerdown',e=>{
  const grip=e.target.closest('[data-grip]'),win=grip?null:e.target.closest('.panes:not(.set) .wt')?.closest('[data-w]');if(!grip&&!win||e.button||e.target.closest('button')||!s.desktop||s.view!=='mail')return
  const w=grip?grip.dataset.grip:win.dataset.w,panes=root.querySelector('.panes'),pb=panes.getBoundingClientRect(),box={w:pb.width,h:pb.height},start={...s.geo[w]},r=(grip||win).closest('.flt,[data-w]').getBoundingClientRect(),ox=e.clientX-r.left,oy=e.clientY-r.top
  let moved=false,pointer
  e.preventDefault()
  // Where the window would tile: before the next tiled pane, or after the last one.
  const slot=()=>{const grid=layout(s.wins).grid,kids=[...panes.querySelectorAll(':scope>.win,:scope>.spine')],i=WINS.filter(k=>k===w||grid.includes(k)).indexOf(w),x=kids[i]?kids[i].getBoundingClientRect().left-pb.left:kids.length?kids.at(-1).getBoundingClientRect().right-pb.left+4:0;return {x,w:w==='reader'||!kids[i]?box.w-x:w==='side'?200:parseFloat(getComputedStyle(panes).getPropertyValue('--wl'))||400}}
  const move=ev=>{
    if(!moved){if(Math.hypot(ev.clientX-e.clientX,ev.clientY-e.clientY)<5)return;moved=true;getSelection().removeAllRanges()
      if(!grip&&s.wins[w]!=='floating'){s.geo[w]={x:r.left-pb.left,y:r.top-pb.top,w:r.width,h:r.height};s.wins=winOp(s.wins,w,'floating');pointerBusy=false;draw();pointerBusy=true}}
    const el=root.querySelector(`[data-w="${w}"]`)?.closest('.flt');if(!el)return
    pointer={x:ev.clientX-pb.left,y:ev.clientY-pb.top}
    if(grip){const g=s.geo[w]=clampGeo({...start,w:start.w+ev.clientX-e.clientX,h:start.h+ev.clientY-e.clientY},box);el.style.width=g.w+'px';el.style.height=g.h+'px';return}
    const g=s.geo[w]=clampGeo({...s.geo[w],x:pointer.x-ox,y:pointer.y-oy},box);el.style.left=g.x+'px';el.style.top=g.y+'px'
    // The hint is a bare DOM node: the next draw() morphs it away, so it needs no state.
    const target=slot(),snap=shouldSnap(pointer,g,box,target.x);let hint=panes.querySelector(':scope>.snap-hint')
    if(snap&&!hint)panes.append(hint=Object.assign(document.createElement('div'),{className:'snap-hint'}))
    if(hint){hint.hidden=!snap;hint.style.left=target.x+'px';hint.style.width=target.w+'px'}
  }
  const up=()=>{
    removeEventListener('pointermove',move);removeEventListener('pointerup',up);removeEventListener('pointercancel',up)
    if(!moved)return
    s.suppressClickUntil=Date.now()+300
    if(!grip&&pointer&&shouldSnap(pointer,s.geo[w],box,slot().x))s.wins=winOp(s.wins,w,'tiled')
    saveWins(s);pointerBusy=false;draw()
  }
  addEventListener('pointermove',move);addEventListener('pointerup',up);addEventListener('pointercancel',up)
})
let swipeGesture,dragGhost,dragKeys=[]
root.addEventListener('pointerdown',event=>{
  const row=event.target.closest('.row');if(!row||!matchMedia('(max-width:760px)').matches||event.pointerType==='mouse'||event.target.closest('button,a'))return
  swipeGesture={row,id:row.dataset.id,x:event.clientX,y:event.clientY,pointer:event.pointerId,horizontal:false,dx:0}
})
root.addEventListener('pointermove',event=>{
  const gesture=swipeGesture;if(!gesture||gesture.pointer!==event.pointerId)return
  const dx=event.clientX-gesture.x,dy=event.clientY-gesture.y
  if(!gesture.horizontal){if(Math.abs(dy)>12&&Math.abs(dy)>Math.abs(dx)){swipeGesture=null;return}if(Math.abs(dx)<12)return;gesture.horizontal=true;gesture.row.setPointerCapture(event.pointerId)}
  event.preventDefault();gesture.dx=dx;gesture.row.style.transform=`translateX(${Math.max(-130,Math.min(0,dx))}px)`
},{passive:false})
const finishSwipe=event=>{const gesture=swipeGesture;if(!gesture||event.pointerId!==gesture.pointer)return;swipeGesture=null;if(gesture.horizontal){s.swipeID=event.type==='pointercancel'?null:gesture.dx<-72?gesture.id:null;s.suppressClickUntil=Date.now()+350;draw()}}
root.addEventListener('pointerup',finishSwipe);root.addEventListener('pointercancel',finishSwipe)
function endDrag(){dragGhost?.remove();dragGhost=null;dragKeys=[];root.querySelectorAll('.drag-target').forEach(el=>el.classList.remove('drag-target'))}
root.addEventListener('dragstart',event=>{
  const row=event.target.closest('.row');if(!row)return
  const m=visible(s)[Number(row.dataset.i)];if(!m||m.pendingLocation){event.preventDefault();return}
  s.cur=Number(row.dataset.i);dragKeys=s.picked.includes(m.id)?[...s.picked]:[m.id]
  event.dataTransfer.setData('application/x-terminal-mail',JSON.stringify({account:s.account.email,scope:s.scope,keys:dragKeys}));event.dataTransfer.effectAllowed='move'
  const blank=document.createElement('canvas');blank.width=blank.height=1;event.dataTransfer.setDragImage(blank,0,0)
  dragGhost=document.createElement('div');dragGhost.className='dragghost';dragGhost.textContent=`${dragKeys.length} CONVERSATION${dragKeys.length===1?'':'S'}`;document.body.append(dragGhost);dragGhost.style.left=event.clientX+12+'px';dragGhost.style.top=event.clientY+12+'px'
})
root.addEventListener('dragover',event=>{
  if(!event.dataTransfer.types.includes('application/x-terminal-mail'))return
  if(dragGhost){dragGhost.style.left=event.clientX+12+'px';dragGhost.style.top=event.clientY+12+'px'}
  const folder=event.target.closest('[data-f]');root.querySelectorAll('.drag-target').forEach(el=>{if(el!==folder)el.classList.remove('drag-target')})
  if(!folder||['vip','flagged'].includes(folder.dataset.f))return
  event.preventDefault();event.dataTransfer.dropEffect='move';folder.classList.add('drag-target');if(dragGhost)dragGhost.textContent=`${dragKeys.length} CONVERSATION${dragKeys.length===1?'':'S'} → ${folder.dataset.f}`
})
root.addEventListener('drop',async event=>{
  const folder=event.target.closest('[data-f]');if(!folder||!event.dataTransfer.types.includes('application/x-terminal-mail')){endDrag();return}
  event.preventDefault();let payload;try{payload=JSON.parse(event.dataTransfer.getData('application/x-terminal-mail'))}catch{endDrag();return}
  if(payload.account!==s.account.email||payload.scope!==s.scope||!Array.isArray(payload.keys)||['vip','flagged'].includes(folder.dataset.f)){endDrag();return}
  s.picked=s.msgs.filter(m=>payload.keys.includes(m.id)).map(m=>m.id);endDrag();if(!s.picked.length)return
  if(folder.dataset.f==='snoozed'){s.overlay='snooze';s.pickI=0;draw();return}
  await mutate('move',SYSTEM_FOLDERS.some(([key])=>key===folder.dataset.f)?{targetRole:folder.dataset.f}:{target:folder.dataset.f})
})
document.addEventListener('dragend',endDrag)
window.addEventListener('offline',()=>{s.offline=true;draw()})
window.addEventListener('online',()=>{s.offline=false;if(s.account?.connected){pool.retry(s.scope).catch(report);loadFolder(s.folder,false,true);if(s.search)pool.remoteSearch(s.scope,s.search).catch(report);if(s.draft)saveDraft()}})
document.addEventListener('visibilitychange',()=>{if(!document.hidden&&s.account?.connected)pool.retry(ALL_MAILBOXES).catch(report)})
window.addEventListener('storage',async event=>{
 if(!s.account?.connected||s.busy||s.leaving||event.key!==mailboxCacheKey(s.account.email)||!event.newValue)return
 try{
  const mailboxes=JSON.parse(event.newValue),account={...s.account,connected:!!mailboxes.length,mailboxes},same=mailboxes.some(mailbox=>sameMailbox(mailbox,s.account.mailbox))
  if(same&&(s.scope!==ALL_MAILBOXES||mailboxes.length>1)){
    s.account=account;pool.sync(account,receive);if(s.draft&&!entryFor(s.draft)){clearTimeout(draftTimer);s.draft=null;s.compose=null}
    if(!pool.forAddress(s.settingsMailbox)){s.settingsMailbox=s.account.mailbox.address;s.identityForm=null;s.ruleEditor=null;if(perMailboxTab())loadSettings(s.tab)}
    await loadFolders();loadOutbox();return
  }
  if(s.draft&&mailboxes.some(box=>mailboxKey(box)===s.draft.mailboxKey))await persistDraft()
  s.view='mail';await useAccount(account,s.scope===ALL_MAILBOXES?s.scope:mailboxes[0]?.address)
 }catch(err){report(err)}
})
window.addEventListener('pagehide',()=>pool.close())
window.addEventListener('resize',()=>{cancelAnimationFrame(listFrame);listFrame=requestAnimationFrame(draw)})
window.addEventListener('pageshow',event=>{if(event.persisted&&s.account?.connected){pool.sync(s.account,receive);loadFolders().catch(report)}})
window.addEventListener('beforeinstallprompt',event=>{event.preventDefault();s.installEvent=event;draw()})
if('serviceWorker' in navigator){
 navigator.serviceWorker.addEventListener('message',({data})=>{
  if(data?.identity&&data.identity.owner===s.account?.email){const entry=pool.get(mailboxKey({address:data.identity.account,id:data.identity.mailboxId}));if(entry)receive({...data.event,mailbox:entry.mailbox,mailboxKey:entry.mailboxKey})}
 })
 if(import.meta.env.PROD)navigator.serviceWorker.register('/sw.js',{type:'module'}).catch(err=>console.error('Offline shell registration failed',err))
}
start().then(async()=>{
 if(s.account?.connected&&params.has('notice')){try{
  const registration=await navigator.serviceWorker.ready,intent=await new Promise((resolve,reject)=>{const channel=new MessageChannel(),timer=setTimeout(()=>{channel.port1.close();reject(new Error('This notification expired.'))},5000);channel.port1.onmessage=({data})=>{clearTimeout(timer);channel.port1.close();resolve(data)};registration.active.postMessage({type:'notification-intent',id:params.get('notice')},[channel.port2])})
  const entry=intent&&pool.get(mailboxKey({address:intent.account,id:intent.mailboxId}));if(!entry||intent.owner!==s.account.email)throw new Error('This notification no longer matches your mailbox.')
  await switchMailbox(intent.account)
  const raw=await entry.client.call('find-message',intent);if(!raw)throw new Error('This message has moved or is no longer available.')
  await loadFolder(raw.folder);if(!s.msgs.some(m=>m.uid===raw.id&&m.uidValidity===raw.uidValidity))s.msgs.unshift(message(raw,raw.folder,entry.mailbox));s.cur=visible(s).findIndex(m=>m.uid===raw.id&&m.uidValidity===raw.uidValidity);s.mobilePane='reader';s.focus='reader';draw();await loadBody();if(['reply','read','archive'].includes(intent.action))await act(intent.action)
 }catch(err){say(errorText(err),true)}finally{history.replaceState(null,'',location.pathname)}}
 if(s.account?.connected&&params.has('mailto')){try{const url=new URL(params.get('mailto'));if(url.protocol==='mailto:'){await newDraft();if(!s.draft)return;s.draft.to=decodeURIComponent(url.pathname);s.draft.subject=url.searchParams.get('subject')||'';s.draft.body=url.searchParams.get('body')||'';draw();await persistDraft()}}catch{say('The mailto link could not be opened.',true)}}
})
// Right-click menus for mail objects; inputs, links, selected text and message bodies keep the native menu.
function menuFor(el){
  const file=el.closest('[data-attachment]'),msg=el.closest('.tm.e[data-thread-key]'),row=el.closest('.row'),folder=el.closest('[data-f]'),win=el.closest('.wt')?.closest('[data-w]')
  if(file){const links=[...file.closest('.files').querySelectorAll('[data-attachment]')].map(link=>({href:link.getAttribute('href'),filename:link.dataset.attachment,mailboxKey:link.dataset.mailboxKey}));return {label:file.dataset.attachment,items:[['Preview','attach-preview'],['Download','attach-download']],links,index:links.findIndex(link=>link.href===file.getAttribute('href'))}}
  if(msg){const raw=current(s)?.threadMessages?.find(m=>m.key===msg.dataset.threadKey),m=raw?message(raw,raw.folder):current(s);if(!m)return null;s.threadMessage=raw?.key;const html=s.bodies[m.id]?.bodyHTML,orig=((entryFor(m)?.prefs||s.prefs).remoteContent==='original')!==!!s.originals?.includes(m.id);return {label:m.subj,items:[['Reply','reply'],['Reply all','reply-all'],['Forward','forward'],...(html?[null,[orig?'Text view':'View original','toggle-original:'+m.id]]:[])]}}
  if(row){const i=Number(row.dataset.i),m=visible(s)[i];if(!m)return null;if(s.picked.length&&!s.picked.includes(m.id))s.picked=[];s.cur=i
    return {label:m.subj,items:[['Open','open'],['Reply','reply'],['Reply all','reply-all'],['Forward','forward'],null,[m.un?'Mark as read':'Mark as unread',m.un?'read':'unread'],[m.fl?'Unflag':'Flag','flag'],['Flag color…','flagc'],m.f==='snoozed'?['Return to inbox','unsnooze']:['Snooze…','snooze'],['Move to…','move'],null,['Archive','archive'],['Junk','junk'],['Trash','trash'],null,[s.picked.includes(m.id)?'Deselect':'Select','select'],['Create rule from sender','rule-from-message']]}}
  if(folder){const f=folder.dataset.f,custom=folder.querySelector('[data-manage-folder]');return {label:f,items:[['Open','go:'+f],...(custom?[['Rename or delete…','manage-folder:'+f]]:[]),...s.scope===ALL_MAILBOXES?[]:[null,['New folder…','new-folder']]]}}
  if(win&&s.desktop){const w=win.dataset.w;return {label:w,items:[['Collapse','win:'+w+':collapse'],['Dock','win:'+w+':docked'],[s.wins[w]==='max'?'Restore':'Maximize','win:'+w+':max']]}}
  return null
}
function openMenu(menu,x,y){pointerBusy=false;s.menu={...menu,x:Math.max(0,Math.min(x,innerWidth-230)),y:Math.max(0,Math.min(y,innerHeight-menu.items.length*24-12))};draw();root.querySelector('.ctx button')?.focus()}
function runMenu(action,menu){
  if(action==='attach-preview'){previewAttachment(menu.index,menu.links);return}
  if(action==='attach-download'){const file=menu.links[menu.index];downloadAttachment(file.href,file.filename,mailboxFor(file)).catch(err=>say(errorText(err),true));return}
  act(action).catch(err=>say(errorText(err),true))
}
root.addEventListener('contextmenu',e=>{
  if(e.target.closest('input,textarea,select,[contenteditable="true"],a[href]:not([data-attachment])')||String(getSelection()))return
  const menu=menuFor(e.target);if(!menu)return
  e.preventDefault();openMenu(menu,e.clientX,e.clientY)
})
window.addEventListener('wheel',()=>{if(s.menu){s.menu=null;draw()}},{passive:true})
