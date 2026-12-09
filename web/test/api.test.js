import assert from 'node:assert/strict'
import test from 'node:test'
import { attachmentBlob, getAccount, proxyImage, removeMailbox, request, saveMailbox, setOwner } from '../src/api.js'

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
