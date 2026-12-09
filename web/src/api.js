import {mailboxHeaders,selectionHeaders} from './accounts.js'

let owner = ''
let account = ''
let mailboxId = ''
export function setOwner(value, address = '', id = '') { owner = value; account = address; mailboxId = id }
const targetHeaders=mailbox=>mailbox?mailboxHeaders(owner,mailbox.address,mailbox.id):mailboxHeaders(owner,account,mailboxId)

export async function request(path, {mailbox,...options} = {}, read = response=>response.status===204?null:response.json()) {
  const response = await fetch(path, {
    credentials: 'same-origin',
    ...options,
    headers: { ...(options.body ? { 'Content-Type': 'application/json' } : {}), ...(owner && (mailbox||path.startsWith('/api/mail/')||path.startsWith('/api/sync/')) ? targetHeaders(mailbox) : {}), ...options.headers },
  })
  if (!response.ok) {
    const body = await response.json().catch(() => ({}))
    const error = new Error(body.error || body.message || `Request failed (${response.status})`)
    error.status = response.status
    throw error
  }
  return read(response)
}

export const requestForMailbox=(mailbox,path,options={},read)=>request(path,{...options,mailbox},read)
export const getAccount=address=>request('/api/me',{headers:selectionHeaders(address)})
export const saveMailbox=(input,relink=false,targetMailbox=null)=>request('/api/accounts',{method:'POST',body:JSON.stringify(input),headers:relink?targetHeaders(targetMailbox):{'X-Mail-Owner':owner}},response=>response.headers.get('X-Mail-Account')||input.email)
export const removeMailbox=(targetMailbox=null)=>request('/api/accounts',{method:'DELETE',headers:targetHeaders(targetMailbox)})

export async function attachmentBlob(path,targetMailbox=null) {
  const response=await fetch(path,{credentials:'same-origin',headers:targetHeaders(targetMailbox)})
  if(!response.ok)throw new Error('Attachment download failed. Refresh the message and try again.')
  return response.blob()
}
export async function downloadAttachment(path,filename,targetMailbox=null) {
  const url=URL.createObjectURL(await attachmentBlob(path,targetMailbox))
  const link=document.createElement('a');link.href=url;link.download=filename;link.click()
  setTimeout(()=>URL.revokeObjectURL(url),30000)
}

export async function proxyImage(url,targetMailbox=null){
 const response=await fetch('/api/mail/remote-image',{method:'POST',credentials:'same-origin',headers:{'Content-Type':'application/json',...targetHeaders(targetMailbox)},body:JSON.stringify({url})})
 if(!response.ok)throw new Error('Remote image could not be loaded.')
 return response.blob()
}
