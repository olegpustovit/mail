import {mailboxHeaders,selectionHeaders} from './accounts.js'

let owner = ''
let account = ''
let mailboxId = ''
export function setOwner(value, address = '', id = '') { owner = value; account = address; mailboxId = id }

export async function request(path, options = {}, read = response=>response.status===204?null:response.json()) {
  const response = await fetch(path, {
    credentials: 'same-origin',
    ...options,
    headers: { ...(options.body ? { 'Content-Type': 'application/json' } : {}), ...(owner && (path.startsWith('/api/mail/')||path.startsWith('/api/sync/')) ? mailboxHeaders(owner,account,mailboxId) : {}), ...options.headers },
  })
  if (!response.ok) {
    const body = await response.json().catch(() => ({}))
    const error = new Error(body.error || body.message || `Request failed (${response.status})`)
    error.status = response.status
    throw error
  }
  return read(response)
}

export const getAccount=address=>request('/api/me',{headers:selectionHeaders(address)})
export const saveMailbox=(input,relink=false)=>request('/api/accounts',{method:'POST',body:JSON.stringify(input),headers:relink?mailboxHeaders(owner,account,mailboxId):{'X-Mail-Owner':owner}},response=>response.headers.get('X-Mail-Account')||input.email)
export const removeMailbox=()=>request('/api/accounts',{method:'DELETE',headers:mailboxHeaders(owner,account,mailboxId)})

export async function attachmentBlob(path) {
  const response=await fetch(path,{credentials:'same-origin',headers:mailboxHeaders(owner,account,mailboxId)})
  if(!response.ok)throw new Error('Attachment download failed. Refresh the message and try again.')
  return response.blob()
}
export async function downloadAttachment(path, filename) {
  const url=URL.createObjectURL(await attachmentBlob(path))
  const link=document.createElement('a');link.href=url;link.download=filename;link.click()
  setTimeout(()=>URL.revokeObjectURL(url),30000)
}

export async function proxyImage(url){
 const response=await fetch('/api/mail/remote-image',{method:'POST',credentials:'same-origin',headers:{'Content-Type':'application/json',...mailboxHeaders(owner,account,mailboxId)},body:JSON.stringify({url})})
 if(!response.ok)throw new Error('Remote image could not be loaded.')
 return response.blob()
}
