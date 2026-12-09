import {open,read,all} from './replica/storage.js'
import {activeMailbox,replicaName} from './accounts.js'

export async function startupWindow(account,folder){
  const {address,id}=activeMailbox(account)
  const db=await open(replicaName(account.email,address,id))
  try{
    const [snapshot,folders,prefs,sync,transactions]=await Promise.all([
      read(db,'snapshots',folder),all(db,'folders'),read(db,'settings','preferences'),read(db,'settings','sync'),all(db,'transactions')
    ])
    return snapshot?.msgs?.length?{snapshot,folders,prefs,sync,transactions}:null
  }finally{db.close()}
}
