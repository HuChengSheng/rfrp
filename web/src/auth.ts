export type Session = {mode:'session', username:string, role:'admin'|'viewer', remainingMs:number}
export type Access = Session | {mode:'open'} | {mode:'login'}

export async function request(action:'session'|'login'|'logout', body?:{username:string,password:string}):Promise<Access> {
  const controller = new AbortController()
  const timer = window.setTimeout(()=>controller.abort(), 10000)
  try {
    const res = await fetch('/console/api/'+action, {
      method: action === 'session' ? 'GET' : 'POST',
      cache:'no-store', credentials:'same-origin', redirect:'error', signal:controller.signal,
      headers: { 'X-Rfrp-Console':'1', 'Content-Type':'application/json' },
      body:body && JSON.stringify(body)
    })
    if (!res.ok) throw res.status
    if (action==='logout') return {mode:'login'}
    const result:Access = await res.json()
    if (result.mode==='session' && Number.isFinite(result.remainingMs)) return result
    if (action==='session' && (result.mode==='open' || result.mode==='login')) return result
    throw new Error('Invalid console session response')
  } finally { clearTimeout(timer) }
}
