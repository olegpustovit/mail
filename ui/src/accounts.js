export const providers={icloud:'iCloud',gmail:'Gmail'}
export const ALL_MAILBOXES='all'
export const mailboxKey=mailbox=>mailbox?mailbox.address+(mailbox.id?':'+mailbox.id:''):''
export const providerTag=provider=>(provider||'MAIL').toUpperCase()

export function mailboxLabel(mailbox,mailboxes=[]){
  if(!mailbox?.address)return providerTag(mailbox?.provider)
  const peers=mailboxes.filter(item=>item.provider===mailbox.provider&&!sameMailbox(item,mailbox))
  if(!peers.length)return providerTag(mailbox.provider)
  const local=mailbox.address.split('@')[0]
  return peers.some(item=>item.address.split('@')[0]===local)?mailbox.address:local
}

export function activeMailbox(account){
  if(!account||account.connected===false)return null
  if(account.mailbox!==undefined)return account.mailbox?.address?account.mailbox:null
  return account.icloud_email?{address:account.icloud_email,provider:'icloud'}:null
}

export function normalizeAccount(account){
  const mailbox=activeMailbox(account)
  const mailboxes=(account.mailboxes||[]).filter(item=>item.address)
  if(mailbox&&!mailboxes.some(item=>item.address===mailbox.address))mailboxes.push(mailbox)
  return {...account,mailbox,mailboxes,connected:!!mailbox}
}

export function selectionHeaders(address){
  return address?{'X-Mail-Account':address}:{}
}

export function mailboxHeaders(owner,address,id){
  return {'X-Mail-Owner':owner,'X-Mail-Account':address,...id&&{'X-Mail-Mailbox':id}}
}

export function sameMailbox(first,second){
  return !!first&&!!second&&first.address===second.address&&(first.id||'')===(second.id||'')
}

const tabKey='mail.selectedMailbox'
const legacyKey='mail.lastAccount'
const ownerKey='mail.lastOwner'
export const mailboxCacheKey=email=>'mail.mailboxes:'+email
export const replicaName=(owner,address,id)=>'terminal-mail:'+owner+':'+address+(id?':'+id:'')

function parse(value){
  try{return JSON.parse(value)}catch{return null}
}

export function selectedMailbox(tab){
  return parse(tab.getItem(tabKey))
}

export function selectMailbox(tab,email,address,id){
  tab.setItem(tabKey,JSON.stringify({email,scope:address===ALL_MAILBOXES?ALL_MAILBOXES:'single',address,id}))
}

export function selectScope(tab,email,scope,mailbox){
  tab.setItem(tabKey,JSON.stringify({email,scope,address:mailbox?.address||'',id:mailbox?.id||''}))
}

export function defaultScope(mailboxes,selection,wantedAddress){
  if(!wantedAddress&&(selection?.scope===ALL_MAILBOXES||(!selection&&mailboxes.length>1)))return ALL_MAILBOXES
  const wanted=wantedAddress||selection?.address
  return mailboxes.find(mailbox=>mailbox.address===wanted)?.address||mailboxes[0]?.address||''
}

export function rememberMailboxes(store,email,mailboxes){
  store.setItem(mailboxCacheKey(email),JSON.stringify(mailboxes))
  store.setItem(ownerKey,email)
  store.removeItem(legacyKey)
}

export function offlineAccount(store,selection,address){
  const lastOwner=store.getItem(ownerKey)
  if(selection&&lastOwner&&selection.email!==lastOwner)return null
  const email=selection?.email||lastOwner
  if(email){
    const mailboxes=parse(store.getItem(mailboxCacheKey(email)))||[]
    const all=address===ALL_MAILBOXES||(!address&&selection?.scope===ALL_MAILBOXES)
    const wanted=all?(selection?.address&&selection.address!==ALL_MAILBOXES?selection.address:mailboxes[0]?.address):address||selection?.address||(!selection?mailboxes[0]?.address:null)
    const mailbox=mailboxes.find(item=>item.address===wanted&&(wanted!==selection?.address||sameMailbox(item,selection)))
    if(mailbox)return {email,mailbox,mailboxes,connected:true}
  }
  const legacy=parse(store.getItem(legacyKey))
  const mailbox=activeMailbox(legacy)
  if(mailbox&&!selection?.id&&(!selection||legacy.email===selection.email)&&(!(address||selection?.address)||mailbox.address===(address||selection.address)))return normalizeAccount(legacy)
  return null
}

export function forgetMailboxes(store,tab,email){
  const lastOwner=store.getItem(ownerKey)
  if(email||lastOwner)store.removeItem(mailboxCacheKey(email||lastOwner))
  if(!email||email===lastOwner)store.removeItem(ownerKey)
  store.removeItem(legacyKey)
  tab.removeItem(tabKey)
}
