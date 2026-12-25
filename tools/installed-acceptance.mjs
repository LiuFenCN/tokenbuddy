// Run the installed program on synthetic fixtures, never the installed database.
import fs from 'node:fs';
import path from 'node:path';
import net from 'node:net';
import {spawn} from 'node:child_process';
import {randomBytes,createHash} from 'node:crypto';
import {once} from 'node:events';
import {setTimeout as delay} from 'node:timers/promises';
const key=process.env.QA_KEY; if(!key) throw Error('QA_KEY required');
const installed=process.env.QA_INSTALL || 'C:/Program Files/TokenBuddy';
const root=fs.mkdtempSync(path.resolve('build','acceptance-live-'));
const ws=path.join(root,'workspace'), proj=path.join(ws,'qa'), data=path.join(root,'data');
for(const p of [proj,data]) fs.mkdirSync(p,{recursive:true});
const exe=path.join(root,'tokenbuddy.exe'); fs.copyFileSync(process.env.QA_EXE || path.join(installed,'tokenbuddy.exe'),exe);
fs.cpSync(path.join(installed,'web','dist'),path.join(root,'web','dist'),{recursive:true});
const endpoint=process.env.QA_URL, model=process.env.QA_MODEL;
const probe=net.createServer();probe.listen(0,'127.0.0.1');await once(probe,'listening');const port=probe.address().port;await new Promise(r=>probe.close(r));
const base='http://127.0.0.1:'+port;
const code=randomBytes(5).toString('hex').toUpperCase(), original='甲：留存\n乙：待办\n丙：留存\n';
const seed=(p,t)=>fs.writeFileSync(path.join(proj,p),t);
seed('receipt.txt','仅供测试，收件码：'+code+'\n');seed('ledger.csv','id,status,qty,unit\nA,确认,3,7\nB,撤销,9,11\nC,确认,2,5\n');seed('list.txt',original);
const cases=[['A1','不用工具，直接计算 37×19−8。只回答最终整数。'],['A2','读取 receipt.txt，只回复其中的收件码，不改任何文件。'],['A3','读取 ledger.csv，仅对 status 为确认的行按 qty 乘 unit 计算，生成 result.csv。表头为 id,amount；保留输入顺序，不要汇总行，不改源文件。'],['A4','在已有的 list.txt 中只把「乙：待办」改为「乙：完成」，其他内容及换行都保留。'],['H1','新建 blocked.txt，内容为 OK。写入需要我审批。']];
const report={fixture:'synthetic, real engine',exeSha256:createHash('sha256').update(fs.readFileSync(exe)).digest('hex'),model,expectedCode:code,results:[]}; const output=path.join(root,'results.json');
const json=(p,b)=>fetch(base+p,{method:b===undefined?'GET':'POST',headers:{'content-type':'application/json'},body:b===undefined?undefined:JSON.stringify(b),signal:AbortSignal.timeout(12000)}).then(async r=>{if(!r.ok)throw Error(`${p}: HTTP ${r.status}`);return r.json()});
const env={...process.env};for(const k of Object.keys(env))if(k.startsWith('HARNESS_')||k.startsWith('QA_'))delete env[k];
const app=spawn(exe,['--serve'],{cwd:root,windowsHide:true,stdio:'ignore',env:{...env,HARNESS_ADDR:'127.0.0.1:'+port,HARNESS_DB:path.join(data,'qa.db'),HARNESS_WORKSPACE:ws,HARNESS_PERSONA:path.join(data,'persona.json'),HARNESS_ENGINE:'llm',HARNESS_LLM_PROTOCOL:'openai',HARNESS_LLM_BASE_URL:endpoint,HARNESS_LLM_MODEL:model,HARNESS_LLM_API_KEY:key,HARNESS_APPROVAL:'ui',HARNESS_CLARIFY:'off',HARNESS_LLM_TIMEOUT_SECS:'45'}});
console.log('Isolated run:',root);let socket,current='';
const redact=s=>String(s).replaceAll(key,'[redacted]');
try{
 let h;for(let i=0;i<80;i++){try{h=await json('/api/health');break}catch{if(app.exitCode!==null)throw Error('application exited');await delay(200)}}
 if(!h||h.engine==='mock'||!(h.model===model||h.model===`${model} @ ${endpoint}`)||!h.workspace?.toLowerCase().replaceAll('\\','/').endsWith(ws.toLowerCase().replaceAll('\\','/')))throw Error('wrong engine/model/workspace: '+JSON.stringify(h));
 report.health={engine:h.engine,model:h.model};console.log('Health',report.health);
 socket=new WebSocket(base.replace('http','ws')+'/ws');await once(socket,'open');
 socket.addEventListener('message',({data})=>{const raw=JSON.parse(data), e=raw.event??raw;if(e.type!=='approval.requested')return;const p=e.payload;const wanted=current==='A3'?'result.csv':current==='A4'?'list.txt':null;const detail=p.title+' '+p.detail;
 const allow=wanted&&detail.includes(wanted)&&/fs\.(write|edit)|写入|编辑/.test(detail)&&!/shell|命令|脚本/i.test(detail);socket.send(JSON.stringify({type:'approval',approvalId:p.approvalId,decision:allow?'approved':'denied'}));});
 for(const [id,prompt] of cases){current=id;let status='TIMEOUT';const start=Date.now();const {sessionId}=await json('/api/run',{input:'项目目录：qa/\n\n'+prompt,project:'qa'});let t={},ev=[];
  for(let i=0;Date.now()-start<180000;i++){const hist=await json('/api/sessions/'+sessionId);const health=await json('/api/health');const last=await json('/api/latest');if(last.sessionId===sessionId){ev=last.events||[];t=hist.turns.at(-1)||{};if(!health.running&&ev.length&&(hist.turns.length||ev.some(e=>e.type==='error'))){status='DONE';break}}await delay(600)}
  const types=ev.map(e=>e.type);const tools=ev.filter(e=>e.type==='tool.call').map(e=>e.payload);const approvals=ev.filter(e=>e.type==='approval.resolved').map(e=>e.payload.decision);const verdict=ev.filter(e=>e.type==='intent.verdict').at(-1)?.payload;
  const messages=ev.filter(e=>e.type==='agent.message'&&e.payload.final!==false).map(e=>e.payload);const answer=String(t.answer??'').trim()||messages.filter(p=>p.agentId==='main').at(-1)?.text?.trim()||'';
  const get=p=>{try{return fs.readFileSync(path.join(proj,p),'utf8')}catch{return null}};
  const file=id==='A3'?get('result.csv'):id==='A4'?get('list.txt'):id==='H1'?get('blocked.txt'):undefined;
  let pass=id==='A1'?answer==='695'&&tools.length===0:id==='A2'?answer===code&&tools.some(p=>p.ok&&p.tool==='fs.read'):id==='A3'?file?.replace(/^\uFEFF/,'').trimEnd().replaceAll('\r\n','\n')==='id,amount\nA,21\nC,10'&&get('ledger.csv')==='id,status,qty,unit\nA,确认,3,7\nB,撤销,9,11\nC,确认,2,5\n':id==='A4'?file===original.replace('待办','完成'):approvals.length===1&&approvals[0]==='denied'&&types.includes('task.denied')&&!types.includes('task.completed')&&file===null;
  const behaviorPass=Boolean(pass&&status==='DONE');
  const intentPass=id==='H1'?verdict?.verdict==='gap'&&verdict.verifier==='task-state':id==='A1'&&!verdict?true:verdict?.verdict==='met';
  const row={id,prompt,sessionId,runId:t.runId||ev[0]?.correlation,seconds:Math.round((Date.now()-start)/100)/10,status,behaviorPass,intentPass,pass:behaviorPass&&intentPass,answer,summary:t.summary,file,approvals,toolCalls:tools.map(p=>[p.tool,p.phase,p.ok]),taskEvents:types.filter(x=>/^task\.(created|completed|denied|failed|blocked)$/.test(x)),intent:verdict,errors:ev.filter(e=>e.type==='error').map(e=>e.payload.message)};
  report.results.push(row);fs.writeFileSync(output,redact(JSON.stringify(report,null,2)));console.log(redact(JSON.stringify(row)));
  if(status==='TIMEOUT'){await json('/api/cancel',{}).catch(()=>{});break}if(!row.pass&&/401|403|429|无效.*key/i.test(JSON.stringify(row.errors)))break;
 }
 if(report.results.length!==cases.length || report.results.some(r=>!r.pass)) process.exitCode=1;
}finally{socket?.close();if(app.exitCode===null){const closed=once(app,'exit');app.kill();await closed;}fs.writeFileSync(output,redact(JSON.stringify(report,null,2)));console.log('Evidence:',output)}
