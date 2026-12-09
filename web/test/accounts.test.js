import assert from 'node:assert/strict'
import test from 'node:test'
import {normalizeAccount,offlineAccount,rememberMailboxes,replicaName,selectedMailbox,selectMailbox} from '../src/accounts.js'
import {connectView,mailView} from '../src/views.js'

const email='owner@example.com',icloud={address:'person@icloud.com',provider:'icloud'},gmail={address:'person@work.example',provider:'gmail',id:'generation-1'}
const legacy={email,icloud_email:icloud.address,connected:true}
const storage=()=>{
  const data=new Map()
  return {getItem:key=>data.get(key)||null,setItem:(key,value)=>data.set(key,value),removeItem:key=>data.delete(key)}
}

test('an explicit mailbox takes precedence over the legacy iCloud field',()=>{
  assert.deepEqual(normalizeAccount(legacy).mailboxes,[icloud])
  const modern=normalizeAccount({...legacy,mailbox:gmail,mailboxes:[icloud,gmail]})
  assert.deepEqual(modern.mailbox,gmail)
  assert.equal(modern.icloud_email,icloud.address)
  assert.equal(normalizeAccount({...legacy,connected:false}).mailbox,null)
  assert.equal(replicaName(email,icloud.address),'terminal-mail:'+email+':'+icloud.address)
  assert.notEqual(replicaName(email,gmail.address,gmail.id),replicaName(email,gmail.address,'generation-2'))
})

test('offline selection is tab-local and cannot pick up another identity or link generation',()=>{
  const store=storage(),firstTab=storage(),secondTab=storage()
  store.setItem('mail.lastAccount',JSON.stringify(legacy))
  assert.deepEqual(offlineAccount(store,null).mailbox,icloud)
  assert.equal(offlineAccount(store,null,gmail.address),null)
  rememberMailboxes(store,email,[icloud,gmail])
  assert.deepEqual(offlineAccount(store,null).mailbox,icloud)
  selectMailbox(firstTab,email,icloud.address)
  selectMailbox(secondTab,email,gmail.address,gmail.id)
  assert.deepEqual(offlineAccount(store,selectedMailbox(firstTab)).mailbox,icloud)
  assert.deepEqual(offlineAccount(store,selectedMailbox(secondTab)).mailbox,gmail)
  assert.equal(offlineAccount(store,{email:'other@example.com',address:gmail.address,id:gmail.id}),null)
  rememberMailboxes(store,email,[icloud,{...gmail,id:'generation-2'}])
  assert.equal(offlineAccount(store,selectedMailbox(secondTab)),null)
  rememberMailboxes(store,'other@example.com',[icloud])
  assert.equal(offlineAccount(store,selectedMailbox(firstTab)),null)
})

test('Gmail linking accepts Workspace addresses and Account settings list both providers',()=>{
  const gmailForm=connectView({linkProvider:'gmail',linkEmail:gmail.address})
  assert.match(gmailForm,/2-Step Verification/)
  assert(gmailForm.includes('myaccount.google.com/apppasswords'))
  assert.match(gmailForm,/Gmail or Google Workspace address/)
  assert.match(gmailForm,/value="person@work.example"/)
  const account=normalizeAccount({...legacy,mailbox:gmail,mailboxes:[icloud,gmail]})
  const html=mailView({account,msgs:[],folder:'inbox',folders:[],cur:-1,picked:[],prefs:{},counts:{},bodies:{},view:'settings',tab:'account',mobilePane:'list'})
  assert.match(html,/data-a="add-mailbox"/)
  assert.match(html,/data-a="switch-mailbox:person@icloud.com"/)
  assert.match(html,/person@work.example.*aria-current="true">ACTIVE/)
  assert.match(html,/Unlink Gmail/)
})
