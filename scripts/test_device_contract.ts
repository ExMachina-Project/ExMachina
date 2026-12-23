#!/usr/bin/env -S npx tsx
/** 只核验内存协议，不执行发现、配对或媒体操作。 */
import assert from "node:assert/strict";
import { createDevicesApi, deviceError, DeviceApiError, parseDeviceDirectory, parseDeviceNodes, type DeviceCommand } from "../client/src/api/devices";
import type { RequestJson } from "../client/src/api/core";
import { deviceFixture, pairedSpeaker, audioReceipt, deviceNode } from "./fixtures/devices";

const valid = deviceFixture();
assert.equal(parseDeviceDirectory(valid).devices[0].record.grants[0].agentId,"machina");
for (const mutate of [
  (v: any) => {v.devices[0].record.endpoint="http://private.invalid/snapshot";},
  (v: any) => {v.devices[0].record.approvedAddresses=[];},
  (v: any) => {v.devices[0].record.grants[0].token="fixture";},
  (v: any) => {v.devices[0].record.pairingKey="fixture";},
  (v: any) => {v.devices[0].runtime.status=["connected"];},
  (v: any) => {v.candidates[0].endpoint="fixture";},
  (v: any) => {v.adapters[0].transports=["bluetooth","bluetooth"];},
  (v: any) => {v.activeRequests=[{requestId:" ",deviceId:"fixture-camera",agentId:"machina",capability:"image_capture",cancellationRequested:false}];},
  (v: any) => {v.devices[0].record.grants[0].deviceId="other";},
  (v: any) => {v.devices[0].record.grants[0].capabilities=["audio_output"];},
  (v: any) => {v.devices[0].runtime.status="pretend-success";},
  (v: any) => {v.devices.push(v.devices[0]);},
  (v: any) => {v.candidates.push(v.candidates[0]);},
  (v: any) => {v.adapters[0].apiVersion=2;},
  (v: any) => {v.activeRequests=[{requestId:"request",deviceId:"fixture-camera",agentId:"machina",capability:"image_capture",cancellationRequested:"yes"}];},
]) {const v=structuredClone(valid); mutate(v); assert.throws(()=>parseDeviceDirectory(v),DeviceApiError);}
assert.equal(deviceError({code:"device_commit_unconfirmed",commitUnconfirmed:true,requestId:"r",error:"未知"},503).commitUnconfirmed,true);
assert.equal(deviceError({code:"unsupported",error:"无后端"},501).commitUnconfirmed,false);
for (const value of [{code:"device_commit_unconfirmed",requestId:"original-publication",commitUnconfirmed:true,error:"审计未知"},
  {code:"cancelled",requestId:"original-publication",commitUnconfirmed:false,error:"原范围失效"}]) {
  const failure = deviceError({...value,replayAllowed:false,retryAutomatically:false},value.commitUnconfirmed?503:409);
  assert.equal(failure.requestId,"original-publication"); assert.equal(failure.commitUnconfirmed,value.commitUnconfirmed);
  assert.equal(failure.retryAutomatically,false); assert.equal(failure.replayAllowed,false);
}

const calls:Array<{path:string;init?:RequestInit}>=[];
let features=true; let fail=false;
const req:RequestJson=async<T>(path:string,init?:RequestInit):Promise<T>=>{
  calls.push({path,init});
  if(path==="/health") return {features:features?["device-connectivity-v1"]:[]} as T;
  if(init?.method){
    if(fail)throw new DeviceApiError("device_commit_unconfirmed","r",true,"未知");
    const receipt = {experimental:true,requestId:"r",status:"succeeded"};
    return (path.endsWith("/camera-confirmation") ? {...receipt, result:{confirmationPending:true,oneUse:true,expiresInSecs:60}}
      : {...receipt, imageCount:1, stagedForSession:"a", summary:"单帧已验证 requestId=r"}) as T;
  }
  return structuredClone(valid) as T;
};
const api=createDevicesApi(req);
await api.list("/fixture/原项目");
assert.equal(calls.filter(c=>c.init?.method).length,0,"目录读取不扫描、不采集");
assert.equal(new Headers(calls.at(-1)!.init?.headers).get("X-Exm-Workspace"),encodeURIComponent("/fixture/原项目"));
const who={agentId:"machina",sessionId:"a"};
await api.command("/fixture/原项目",{kind:"confirm_camera",deviceId:"fixture-camera",subject:who,confirmed:true});
await api.command("/fixture/原项目",{kind:"camera_capture",deviceId:"fixture-camera",subject:who});
assert.deepEqual(JSON.parse(String(calls.at(-1)!.init?.body)),who,"模型动作正文不能携带确认token或管理actor");
features=false;
const before=calls.filter(c=>c.init?.method).length;
await assert.rejects(api.command("/fixture/原项目",{kind:"camera_capture",deviceId:"fixture-camera",subject:who}),DeviceApiError);
assert.equal(calls.filter(c=>c.init?.method).length,before,"不支持协议时不回退");
features=true;fail=true;
await assert.rejects(api.command("/fixture/原项目",{kind:"audio_play",deviceId:"fixture-speaker",subject:who,asset:"voice.mp3"}),DeviceApiError);
assert.equal(calls.filter(c=>c.init?.method).length,before+1,"未知交付仅发送一次，不轮询重试/不播放其他设备");
const abort=new AbortController();abort.abort();
await assert.rejects(api.command("/fixture/原项目",{kind:"camera_capture",deviceId:"fixture-camera",subject:who},abort.signal));
assert.equal(calls.filter(c=>c.init?.method).length,before+1);

const canary = "SYNTHETIC-PRIVATE-VALUE";
const withError = structuredClone(valid);
withError.devices[0].runtime.lastError = { category: "unavailable", message: canary };
assert.ok(!JSON.stringify(parseDeviceDirectory(withError)).includes(canary));
assert.ok(!String(deviceError({code:"forbidden",error:canary},403)).includes(canary));
assert.equal(deviceError({ status: "succeeded", commitUnconfirmed:false }, 202).commitUnconfirmed, true);
for (const change of [{ status:"pending" }, { commitUnconfirmed:"false" }, { replayAllowed:1 }, { retryAutomatically:true }, { requestId:" " }, { experimental:false }]) {
  const error=deviceError({ code:"unavailable", status:"failed", commitUnconfirmed:false, ...change },503);
  assert.ok(error.commitUnconfirmed && !error.retryAutomatically && !error.replayAllowed);
}
const speaker = pairedSpeaker(); const node = deviceNode(speaker);
assert.deepEqual(parseDeviceNodes({deviceNodesAvailable:true,deviceNodes:[node]}), [node]);
assert.deepEqual(parseDeviceNodes({deviceNodesAvailable:true,deviceNodes:[]}), []);
assert.equal(parseDeviceNodes({deviceNodesAvailable:false,deviceNodes:[]}), null);
assert.equal(parseDeviceNodes({nodes:[],edges:[]}), null);
for (const nodes of [[node,node], [{...node, token:canary}], [{...node, nodeType:"agent"}], [{...node, grants:valid.devices[0].record.grants}]]) {
  assert.equal(parseDeviceNodes({deviceNodesAvailable:true,deviceNodes:nodes}), null);
}

const play: DeviceCommand = { kind:"audio_play", deviceId:speaker.record.id, subject:who, asset:"voice.wav" };
const audio = audioReceipt("action");
const receipt = (result: unknown) => ({ experimental:true, status:"succeeded", requestId:"action", result });
const grant: DeviceCommand = {kind:"grant",deviceId:play.deviceId,subject:who,confirmed:true,capabilities:["audio_output"]};
const pair = { ...grant, kind: "pair" as const };
const paired = { ...speaker, runtime: { ...speaker.runtime, requestId:"action", status:"disconnected" } };
const once = {confirmationPending:true,oneUse:true,expiresInSecs:60};
const cancel: DeviceCommand = {kind:"cancel",deviceId:play.deviceId,subject:who,requestId:"original"};
const discover: DeviceCommand = {kind:"discover",request:{transport:"bluetooth",scope:"fixture",durationSecs:2,maxResults:1},confirmed:true};
const capture: DeviceCommand = {kind:"camera_capture",deviceId:"fixture-camera",subject:who};
const image = {...audio, summary:`已验证 requestId=action · ${canary}`, imageCount:1};
let dispatched = 0;
function run(command: DeviceCommand, reply: unknown, beforeSend?: () => void) {
  return createDevicesApi(async <T>(path: string, init?: RequestInit) => {
    if (path === "/health") return {features:["device-connectivity-v1"]} as T;
    assert.equal(new Headers(init?.headers).get("X-Exm-Workspace"),encodeURIComponent("/fixture/project"));
    assert.equal(init?.redirect, "error"); dispatched++;
    return reply as T;
  }).command("/fixture/project",command,undefined,beforeSend);
}
const good: [DeviceCommand, unknown][] = [
  [discover,receipt({candidates:valid.candidates})], [discover,receipt({candidates:[]})], [pair,receipt(paired)],
  [{...pair,capabilities:[]},receipt({...paired,record:{...speaker.record,grants:[]}})], [grant,receipt(speaker)],
  [grant,receipt({...speaker,runtime:{...speaker.runtime,status:"unavailable",lastError:{category:"unavailable",message:canary}}})],
  [{kind:"connect",deviceId:play.deviceId},receipt({...speaker,runtime:{...speaker.runtime,requestId:"action"}})],
  [{kind:"disconnect",deviceId:play.deviceId},receipt({...paired,runtime:{...paired.runtime,requestId:"action"}})],
  [{kind:"revoke",deviceId:play.deviceId},receipt({...speaker,record:{...speaker.record,grants:[{...speaker.record.grants[0],revokedAt:"2026-12-03T01:00:00Z"}]}})],
  [{kind:"unpair",deviceId:play.deviceId},receipt({removed:true})], [cancel,receipt({cancellationRequested:true,stopped:false})], [play,audio], [capture,image],
  [capture,{...image,summary:"单帧已验证可交付当前会话视觉链，requestId=action"}],
];
for (const [command, reply] of good) {
  const received = await run(command,reply); assert.equal(received.status,"succeeded"); assert.ok(!JSON.stringify(received).includes(canary));
}
const bad: [DeviceCommand, unknown][] = [
  [discover,receipt({})], [discover,receipt({candidates:[{...valid.candidates[0],transport:"system_audio"}]})],
  [pair,receipt({accepted:true})], [pair,receipt(speaker)], [{...pair,capabilities:[]},receipt(paired)],
  [{...grant,subject:{...who,sessionId:"b"}},receipt(speaker)], [{...grant,subject:{...who,agentId:"other"}},receipt(speaker)],
  [{kind:"connect",deviceId:play.deviceId},receipt(speaker)], [{kind:"connect",deviceId:"other"},receipt(speaker)],
  [{kind:"disconnect",deviceId:play.deviceId},{...receipt(speaker),requestId:"connect"}],
  [{kind:"revoke",deviceId:play.deviceId},receipt(speaker)], [{kind:"unpair",deviceId:play.deviceId},receipt({removed:false})],
  [cancel,receipt({cancellationRequested:true,stopped:true})], [cancel,receipt({cancellationRequested:false,stopped:false})],
  [{kind:"confirm_camera",deviceId:capture.deviceId,subject:who,confirmed:true},receipt({...once,token:canary})],
  [capture,{...image,commitUnconfirmed:true}], [capture,{...image,stagedForSession:"b"}], [capture,{...image,imageCount:0}],
  [capture,{...image,summary:"没有匹配原请求编号"}],
  [capture,{...image,summary:"单帧已验证，requestId=action-2"}], [capture,{...image,summary:"requestId=action requestId=wrong"}],
  [play,{...audio,summary:"accepted"}], [play,{...audio,status:"pending"}], [play,{...audio,stagedForSession:"b"}],
];
for (const change of [{requestId:"wrong"},{deviceId:"other"},{status:"connecting"},{activityComplete:false},{bytes:0},{bytes:1.5},{token:canary}]) {
  bad.push([play,{...audio,summary:JSON.stringify({...JSON.parse(audio.summary),...change})}]);
}
for (const [command,reply] of bad) {
  await assert.rejects(run(command,reply),(error:unknown)=>error instanceof DeviceApiError && error.commitUnconfirmed && !error.retryAutomatically && !error.replayAllowed);
}
const mutable = structuredClone(play);
const frozen = run(mutable,audio); mutable.deviceId="other"; mutable.subject.sessionId="b";
assert.equal((await frozen).stagedForSession,"a");
await assert.rejects(run(play,audio,()=>{ throw new Error("switched"); }), /switched/);
for (const asset of ["/file", "../other", "https://fixture.invalid/voice.wav"]) await assert.rejects(run({...play,asset},audio));
assert.equal(dispatched,good.length+bad.length+1);
console.log(`device protocol contract passed: ${good.length} valid and ${bad.length} invalid command receipts; no replay`);
