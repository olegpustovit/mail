import assert from 'node:assert/strict'
import test from 'node:test'
import { attachmentBlob, downloadAttachment, requestForMailbox, getAccount, proxyImage, removeMailbox, request, saveMailbox, setOwner } from '../src/api.js'

test('request retains HTTP status when the API returns an error string', async () => {
  const originalFetch = globalThis.fetch
  globalThis.fetch = async () => ({ ok: false, status: 401, json: async () => ({ error: 'login_required' }) })
  try {
    await assert.rejects(request('/api/me'), error => error.message === 'login_required' && error.status === 401)
  } finally { globalThis.fetch = originalFetch }
})

test('request treats empty successful responses as null', async () => {
  const originalFetch = globalThis.fetch
  globalThis.fetch = async () => ({ ok: true, status: 204 })
  try { assert.equal(await request('/api/account', { method: 'DELETE' }), null) }
  finally { globalThis.fetch = originalFetch }
})

test('mailbox requests select the address and send a generation only when present', async () => {
  const originalFetch=globalThis.fetch,calls=[]
  globalThis.fetch=async (path,options)=>{
    calls.push({path,...options})
    if(path==='/api/me')return Response.json({connected:true})
    if(path==='/api/accounts'&&options.method==='POST')return new Response(null,{status:204,headers:{'X-Mail-Account':'person@work.example'}})
    return new Response(null,{status:204})
  }
  try{
    const owner='owner@example.com',address='person@work.example'
    setOwner(owner,address,'new-link')
    await getAccount(address)
    const input={email:'Person@work.example',provider:'gmail',password:'synthetic password'}
    assert.equal(await saveMailbox(input),address)
    await request('/api/mail/folders')
    await request('/api/sync/stream')
    await attachmentBlob('/api/mail/attachment')
    await proxyImage('https://example.com/image.png')
    await removeMailbox()
    assert.equal(await saveMailbox(input,true),address)
    setOwner(owner,'legacy@icloud.com')
    await request('/api/mail/folders')
    assert.deepEqual(calls[0].headers,{'X-Mail-Account':address})
    assert.deepEqual(JSON.parse(calls[1].body),input)
    assert.equal(calls[1].headers['X-Mail-Owner'],owner)
    assert.equal(Object.hasOwn(calls[1].headers,'X-Mail-Account'),false)
    assert.equal(Object.hasOwn(calls[1].headers,'X-Mail-Mailbox'),false)
    for(const call of calls.slice(2,8)){
      assert.equal(call.headers['X-Mail-Owner'],owner)
      assert.equal(call.headers['X-Mail-Account'],address)
      assert.equal(call.headers['X-Mail-Mailbox'],'new-link')
    }
    assert.equal(calls[6].method,'DELETE')
    assert.equal(calls[7].method,'POST')
    assert.equal(calls[8].headers['X-Mail-Account'],'legacy@icloud.com')
    assert.equal(Object.hasOwn(calls[8].headers,'X-Mail-Mailbox'),false)
  }finally{setOwner('');globalThis.fetch=originalFetch}
})

test('explicit mailbox overrides are request-local, including account and binary operations',async()=>{
  const originalFetch=globalThis.fetch,originalDocument=globalThis.document,originalTimeout=globalThis.setTimeout,calls=[]
  const link={click(){this.clicked=true}}
  globalThis.fetch=async(path,options)=>{
    calls.push({path,options})
    return new Response('body',{headers:{'X-Mail-Account':'linked@example.com'}})
  }
  globalThis.document={createElement:()=>link}
  globalThis.setTimeout=callback=>callback()
  try{
    const owner='owner@example.com',a={address:'a@example.com',id:'generation-a'},b={address:'b@example.com'}
    setOwner(owner,a.address,a.id)
    const text=response=>response.text()
    assert.deepEqual(await Promise.all([
      requestForMailbox(b,'/api/mail/folders',{headers:{'X-Custom':'yes'}},text),
      request('/api/custom',{mailbox:{...b,id:'generation-b'}},text),
      request('/api/mail/folders',{},text)
    ]),['body','body','body'])
    await saveMailbox({email:b.address},true,b)
    await saveMailbox({email:b.address},false,b)
    globalThis.fetch=async(path,options)=>{calls.push({path,options});return new Response(null,{status:204})}
    await removeMailbox(b)
    await attachmentBlob('/attachments/1',b)
    await downloadAttachment('/attachments/2','report.pdf',b)
    await proxyImage('https://example.com/image.png',b)
    assert.equal(link.clicked,true)
    assert.equal(link.download,'report.pdf')
    setOwner('')
    await requestForMailbox(b,'/api/mail/folders')
    const headers=calls.map(call=>call.options.headers)
    const override={'X-Mail-Owner':owner,'X-Mail-Account':b.address}
    assert.deepEqual(headers[0],{...override,'X-Custom':'yes'})
    assert.deepEqual(headers[1],{...override,'X-Mail-Mailbox':'generation-b'})
    assert.deepEqual(headers[2],{'X-Mail-Owner':owner,'X-Mail-Account':a.address,'X-Mail-Mailbox':a.id})
    assert.deepEqual(headers[3],{'Content-Type':'application/json',...override})
    assert.deepEqual(headers[4],{'Content-Type':'application/json','X-Mail-Owner':owner})
    assert.deepEqual(headers.slice(5,8),[override,override,override])
    assert.deepEqual(headers[8],{'Content-Type':'application/json',...override})
    assert.deepEqual(headers[9],{})
    assert(calls.every(call=>!Object.hasOwn(call.options,'mailbox')))
  }finally{
    setOwner('');globalThis.fetch=originalFetch;globalThis.document=originalDocument;globalThis.setTimeout=originalTimeout
  }
})
