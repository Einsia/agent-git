// Explicit native-registration transport; authentication remains inside the running editor.
import fs from 'node:fs/promises';
import {spawnSync} from 'node:child_process';
import net from 'node:net';
import crypto from 'node:crypto';
import path from 'node:path';

const [requestPath,journalPath]=process.argv.slice(2);
const request=JSON.parse(await fs.readFile(requestPath,'utf8'));
const journal=JSON.parse(await fs.readFile(journalPath,'utf8'));
const app=request.product==='trae'?'Trae':request.product==='trae-cn'?'Trae CN':null;
if(!app||request.cwd!==journal.cwd||request.product!==journal.product||request.source!==journal.source)throw Error('request_binding');
const executable=`/Applications/${app}.app/Contents/MacOS/Electron`;
const appRoot=`/Applications/${app}.app`;
const appURL=`/Applications/${app==='Trae'?'Trae':'Trae%20CN'}.app/Contents/Resources/app/`;
let ws,owned=false,quitting=false,ownedPID=null,ownedStamp=null;
let sequence=0;const pending=new Map();
function command(bin,args){const r=spawnSync(bin,args,{encoding:'utf8',timeout:15000,maxBuffer:1024*1024});if(r.status!==0)throw Error('native_command');return r.stdout;}
function running(){return command('/bin/ps',['-axo','comm=']).split('\n').some(s=>s.includes(`${app}.app/`));}
async function wait(test,ms){const end=Date.now()+ms;while(Date.now()<end){if(await test())return;await new Promise(r=>setTimeout(r,250));}throw Error('native_timeout');}
async function save(){const temp=journalPath+'.native-'+crypto.randomUUID();const file=await fs.open(temp,'wx',0o600);try{const {bridge_port,...durable}=journal;await file.writeFile(JSON.stringify(durable));await file.sync();}finally{await file.close();}await fs.rename(temp,journalPath);const directory=await fs.open(path.dirname(journalPath),'r');try{await directory.sync();}finally{await directory.close();}}
async function evaluate(expression,ms=10000){return await new Promise((resolve,reject)=>{const id=++sequence;const timer=setTimeout(()=>{pending.delete(id);reject(Error('native_response_timeout'));},ms);pending.set(id,m=>{clearTimeout(timer);if(m.error||m.result?.exceptionDetails)reject(Error('native_evaluation'));else resolve(m.result?.result?.value);});ws.send(JSON.stringify({id,method:'Runtime.evaluate',params:{expression,awaitPromise:true,returnByValue:true}}));});}
function ownedIdentity(){if(!ownedPID)return false;try{return command('/bin/ps',['-p',ownedPID,'-o','comm=']).trim()===executable&&command('/bin/ps',['-p',ownedPID,'-o','lstart=']).trim()===ownedStamp&&command('/bin/ps',['-p',ownedPID,'-o','args=']).includes(`--remote-debugging-port=${journal.bridge_port}`);}catch{return false;}}
async function cleanup(){if(quitting)return;quitting=true;try{ws?.close();}catch{}if(owned){if(!ownedIdentity())throw Error('owned_instance_unverified');command('/bin/kill',['-TERM',ownedPID]);await wait(()=>!ownedIdentity()&&!running(),20000);owned=false;}}
for(const signal of ['SIGTERM','SIGINT'])process.once(signal,()=>{cleanup().finally(()=>process.exit(2));});
const identityExpression=`(async()=>{try{const m=await import('@byted-icube/ai-modules-chat');const c=m.default?.Container?.getInstance?.();if(!c?.initialized||typeof m.default?.apis?.image?.uploadImages!=='function')return {ready:false};const o=c.externalOptions;if(!o?.nativeIDEInstantiationService||!o?.nativeIDECreateDecorator)return {ready:false};const a=o.nativeIDEInstantiationService.invokeFunction(x=>x.get(o.nativeIDECreateDecorator('IICubeAuthService')));if(a.getCurrentLoginStatusSync()==='not-login')return {ready:false,loginRequired:true};const u=a.userInfo;const uid=u?.userId;const scope=u?.account?.scope;if(typeof uid!=='string'&&typeof uid!=='number')return {ready:false};const input=new TextEncoder().encode(JSON.stringify([${JSON.stringify(request.product)},String(uid),scope||'']));const digest=await crypto.subtle.digest('SHA-256',input);return {ready:true,account:Array.from(new Uint8Array(digest)).map(b=>b.toString(16).padStart(2,'0')).join(''),title:document.title};}catch{return {ready:false}}})()`;
try{
 if(Number(process.versions.node.split('.')[0])<22)throw Error('node_version');
 const version=command('/usr/libexec/PlistBuddy',['-c','Print :CFBundleShortVersionString',appRoot+'/Contents/Info.plist']).trim();
 if(!(request.product==='trae'?['3.6.24']:['3.4.32','3.4.35']).includes(version))throw Error('unsupported_trae_build');
 const productMetadata=JSON.parse(await fs.readFile(appRoot+'/Contents/Resources/app/product.json','utf8'));
 if(productMetadata.commit!==(request.product==='trae'?'9251c16ff14f90a58d5d097488b02d243dbd7297':'f4408933fbe23b6f418b8795cf3c040020622872'))throw Error('unsupported_trae_build');
 if(running())throw Error('quit_target_first');
 if(journal.in_flight||['installing','installed'].includes(journal.state))throw Error('prior_operation_needs_inspection');
 for(const image of request.images){const data=Buffer.from(image.data,'base64');if(data.length>16*1024*1024||crypto.createHash('sha256').update(data).digest('hex')!==image.sha256)throw Error('image_digest');}
 const server=net.createServer();await new Promise((r,j)=>{server.once('error',j);server.listen(0,'127.0.0.1',r)});const port=server.address().port;await new Promise(r=>server.close(r));
 journal.bridge_port=port;owned=true;command('/usr/bin/open',['-n','-a',app,'--args',`--remote-debugging-port=${port}`,'--remote-debugging-address=127.0.0.1','--new-window',request.cwd]);
 await wait(()=>{const mains=command('/bin/ps',['-axo','pid=,comm=']).split('\n').filter(s=>s.trim().endsWith(executable));if(mains.length!==1)return false;const candidate=mains[0].trim().split(/\s+/)[0];if(!command('/bin/ps',['-p',candidate,'-o','args=']).includes(`--remote-debugging-port=${port}`))return false;ownedPID=candidate;ownedStamp=command('/bin/ps',['-p',candidate,'-o','lstart=']).trim();return true;},15000);
 let page;
 await wait(async()=>{try{const list=await(await fetch(`http://127.0.0.1:${port}/json/list`,{signal:AbortSignal.timeout(1500)})).json();const matches=list.filter(p=>p.type==='page'&&p.url.startsWith('vscode-file://vscode-app'+appURL)&&p.title===path.basename(request.cwd));if(matches.length===1){page=matches[0];return true;}}catch{}return false;},45000);
 const listeners=command('/usr/sbin/lsof',['-nP','-iTCP:'+port,'-sTCP:LISTEN','-Fpn']).split('\n');
 const pid=listeners.find(s=>s.startsWith('p'))?.slice(1);
 if(!pid||pid!==ownedPID||listeners.filter(s=>s.startsWith('n')).some(s=>s!==`n127.0.0.1:${port}`)||command('/bin/ps',['-p',pid,'-o','comm=']).trim()!==executable)throw Error('listener_identity');
 const endpoint=new URL(page.webSocketDebuggerUrl);if(endpoint.hostname!=='127.0.0.1'||Number(endpoint.port)!==port)throw Error('nonlocal_debugger');
 ws=new WebSocket(endpoint);await new Promise((r,j)=>{const t=setTimeout(()=>j(Error('socket_timeout')),5000);ws.onopen=()=>{clearTimeout(t);r()};ws.onerror=()=>{clearTimeout(t);j(Error('socket_failed'))}});
 ws.onmessage=e=>{const m=JSON.parse(e.data);if(pending.has(m.id)){pending.get(m.id)(m);pending.delete(m.id)}};
 let identity;await wait(async()=>{identity=await evaluate(identityExpression);if(identity?.loginRequired)throw Error('trae_login_required');return identity?.ready;},30000);
 if(journal.account&&journal.account!==identity.account)throw Error('account_changed');journal.account=identity.account;journal.build=version;await save();
 for(const image of request.images){
  if(journal.resources[image.sha256])continue;
  const current=await evaluate(identityExpression);if(!current?.ready||current.account!==journal.account||current.title!==path.basename(request.cwd))throw Error('account_or_window_changed');
  journal.in_flight=image.sha256;journal.state='registering';await save();
  const result=await evaluate(`(async()=>{const m=await import('@byted-icube/ai-modules-chat');const r=await m.default.apis.image.uploadImages([{type:'base64',data:${JSON.stringify(image.data)},mimeType:'image/png'}]);return {allSuccess:r.allSuccess,failedCount:r.failedCount,multiMedia:r.multiMedia,results:r.results.map(x=>({index:x.index,success:x.success,tosUri:x.tosUri,width:x.width,height:x.height,errorCode:x.errorCode}))}})()`,90000);
  const after=await evaluate(identityExpression);
  const resource=result?.multiMedia?.[0]?.resource_id;
  const input=Buffer.from(image.data,'base64');
  if(result?.results?.[0]?.width!==input.readUInt32BE(16)||result?.results?.[0]?.height!==input.readUInt32BE(20))throw Error('upload_dimensions_differ');
  if(!result?.allSuccess||result.failedCount!==0||result.multiMedia?.length!==1||result.results?.length!==1||!result.results[0].success||result.results[0].tosUri!==resource||result.multiMedia[0].resource_type!=='image'||after?.account!==journal.account||typeof resource!=='string'||resource.length>2048||!resource.split('/').every(p=>p&&p!=='.'&&p!=='..'&&/^[A-Za-z0-9_.-]+$/.test(p)))throw Error('upload_result_uncertain');
  journal.resources[image.sha256]=resource;journal.in_flight=null;await save();
 }
 journal.state='registered';await save();await cleanup();
 console.log(JSON.stringify({ok:true,registered:Object.keys(journal.resources).length}));
}catch(error){try{await cleanup();}catch{console.error('Native cleanup incomplete; close the target application and inspect registration journal.');}
 console.error(`Image registration stopped: ${/^[a-z_]+$/.test(error.message)?error.message:'native_failure'}. Inspect the private registration journal before retrying.`);process.exitCode=2;
}
