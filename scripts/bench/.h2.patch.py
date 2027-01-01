p='scripts/bench/suites/ui_start.mjs'
s=open(p).read()
s=s.replace("import fs from 'node:fs';","""import fs from 'node:fs';
import http from 'node:http';
import http2 from 'node:http2';
import { execFileSync } from 'node:child_process';
async function h2(url){ const d=fs.mkdtempSync('/tmp/h2'); execFileSync('openssl',['req','-x509','-newkey','rsa:2048','-nodes','-keyout',d+'/k','-out',d+'/c','-days','2','-subj','/CN=localhost'],{stdio:'ignore'});
 const u=new URL(url); const agent=new http.Agent({keepAlive:true});
 const srv=http2.createSecureServer({key:fs.readFileSync(d+'/k'),cert:fs.readFileSync(d+'/c')},(req,res)=>{ const h={}; for(const[k,v]of Object.entries(req.headers)) if(!k.startsWith(':')) h[k]=v; h.host=u.host; if(h.origin) h.origin=url.replace(/\\/$/,'');
  const up=http.request({host:u.hostname,port:u.port,path:req.url,method:req.method,headers:h,agent},(r)=>{ const o={...r.headers}; delete o.connection; delete o['transfer-encoding']; delete o['keep-alive']; res.writeHead(r.statusCode,o); r.pipe(res);}); req.pipe(up);});
 await new Promise(r=>srv.listen(0,'127.0.0.1',r)); return 'https://127.0.0.1:'+srv.address().port; }""",1)
s=s.replace("nodes.set(v.id, { root, token, server: await startLegionServe(v.bin, legionHome, userHome) });","const server=await startLegionServe(v.bin, legionHome, userHome); server.url=await h2(server.url); nodes.set(v.id, { root, token, server });")
s=s.replace("            headless: true,","            headless: true, ignoreHTTPSErrors: true, args:['--ignore-certificate-errors'],")
s=s.replace("  return {\n    id: 'ui-start',","  setTimeout(()=>process.exit(0),3000);\n  return {\n    id: 'ui-start',")
open(p,'w').write(s)
