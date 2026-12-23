/** 真实 WebUI，内存 REST/WS 和受控回执。只断言管理面行为，不接触硬件。 */
import assert from "node:assert/strict";
import type { Locator, Page } from "playwright-core";
import type { UiFixture } from "../ui-regression";
import type { DeviceActiveRequest, DeviceDirectory } from "../../client/src/api/devices";
import { audioReceipt, deviceFixture, deviceNode, pairedSpeaker } from "./devices";
import { nonAuthenticationWrites } from "./request-oracle";
import { settledModal } from "./settled-modal";

interface Runner {
  fixture(desktop: boolean, viewport: { width: number; height: number }): Promise<UiFixture>;
  test(name: string, run: () => Promise<void>): Promise<void>;
  eventually(check: () => boolean | Promise<boolean>, note: string): Promise<void>;
  selectSession(page: Page, id: string): Promise<void>;
  waitForSession(page: Page, id: string, options: { connected: boolean }): Promise<void>;
  storeUrl(page: Page): string;
}

const viewport = { width: 390, height: 844 };
const base = "/nexus/devices";
const speaker = `${base}/fixture-speaker`;
const camera = `${base}/fixture-camera`;
const who = { agentId: "machina", sessionId: "a" };
const workspace = encodeURIComponent("/fixture/project");
const canary = "SYNTHETIC-PRIVATE-FIELD";
const health = {ok:true,features:["device-connectivity-v1","session-workspace-v1","session-target-v1","operation-scope-v1","approval-target-v1"]};
const success = (requestId: string, result: unknown) => ({ experimental:true, status:"succeeded", requestId, result });
const failure = (requestId: string, code: string) => ({ experimental:true, requestId, status:code === "unsupported" ? "unsupported" : "failed", code,
  error:canary, retryAutomatically:false, replayAllowed:false, commitUnconfirmed:code === "device_commit_unconfirmed" });
const confirm = (dialog: Locator) => settledModal(dialog).getByRole("button", { name:"确认上述范围并执行一次", exact:true });
const refresh = (panel: Locator) => panel.getByRole("button", { name:"刷新", exact:true });
const writes = (f: UiFixture) => nonAuthenticationWrites(f.state.requests).map(({method, path, body, workspace}) => ({method, path, body, workspace}));
const post = (path: string, body: unknown = null) => ({ method:"POST", path, body, workspace });
const gate = () => {
  let release!: () => void;
  const wait = new Promise<void>((resolve) => { release = resolve; });
  return { wait, release };
};
const withAudio = (): DeviceDirectory => {
  const d = deviceFixture(); d.candidates = []; d.devices.push(pairedSpeaker());
  d.adapters.push({id:"fixture-bt",apiVersion:1,available:true,status:"connected",transports:["bluetooth"],capabilities:["audio_output"]});
  return d;
};
async function fits(element: Locator) {
  assert.ok(await element.evaluate((node) => node.scrollWidth <= node.clientWidth + 1 && document.documentElement.scrollWidth <= innerWidth + 1), "390px 页面及所在区域均无横向溢出");
}
async function visit(f: UiFixture) {
  await f.page.evaluate(() => { location.hash = "#/nexus"; });
  await f.page.locator(".channels-pane .page-head .ant-segmented-item").filter({ hasText: "智能接入" }).click();
  const panel = f.page.getByTestId("device-panel");
  await panel.getByText("物理设备（实验性）", {exact:true}).waitFor();
  await panel.getByText(/默认关闭，非稳定 API/).waitFor();
  assert.deepEqual(f.state.requests.filter((r) => r.path.startsWith(base)), []);
  return panel;
}
async function open(f: UiFixture, directory: DeviceDirectory) {
  f.state.overrides.set("/health", (_, fulfill) => fulfill(health));
  f.state.overrides.set(base, (_, fulfill) => fulfill(directory));
  const panel = await visit(f); const dialog = f.page.getByRole("dialog");
  await panel.getByRole("button", {name:"使用当前原会话读取设备",exact:true}).click();
  await panel.getByText("已配对设备（与 Agent 拓扑分区）", {exact:true}).waitFor();
  assert.deepEqual(f.state.requests.filter((r) => r.path.startsWith(base)).map(({method,path,workspace}) => ({method,path,workspace})), [{method:"GET",path:base,workspace}]);
  assert.deepEqual(writes(f), []);
  const agent = panel.getByRole("textbox", {name:"明确授权的 Agent 标识"});
  await agent.fill(who.agentId);
  return { panel, dialog, agent, audio:panel.locator('[data-device="fixture-speaker"]'), image:panel.locator('[data-device="fixture-camera"]') };
}
async function closeDialog(f: UiFixture, choice: "keep" | "discard" | "clean" = "discard") {
  const modal = f.page.locator(".device-dialog");
  await settledModal(modal).locator(".ant-modal-footer").getByRole("button",{name:/取.*消/}).click();
  const prompt = modal.locator(".device-discard-prompt");
  if (choice !== "clean") {
    await prompt.waitFor();
    await prompt.getByRole("button",{name:choice === "keep" ? "保留草稿" : "明确放弃草稿",exact:true}).click();
    if (choice === "keep") { await prompt.waitFor({state:"detached"}); await modal.waitFor(); return; }
  }
  await modal.waitFor({state:"hidden"});
}
async function completed(panel: Locator, dialog: Locator, id: string) {
  await dialog.waitFor({state:"hidden"});
  await panel.getByTestId("device-result").filter({hasText:id}).getByText(/succeeded/).waitFor();
}

export async function registerDeviceManagementRegressions(runner: Runner) {
  for (const size of [{ width: 1440, height: 900 }, { width: 390, height: 844 }, { width: 420, height: 480 }]) {
    await runner.test(`WebUI physical devices local inventory search and pagination preserve authority ${size.width}x${size.height}`, async () => {
      const f = await runner.fixture(false, size);
      try {
        const d = withAudio();
        const original = pairedSpeaker();
        d.devices = Array.from({ length: 27 }, (_, index) => {
          const record = { ...structuredClone(original.record), id: `inventory-speaker-${index}`, name: index < 2 ? `同名音响 ${"长名称".repeat(25)}` : `Inventory ${index}` };
          record.grants = record.grants.map((grant) => ({ ...grant, deviceId: record.id }));
          return { record, runtime: { ...original.runtime } };
        });
        d.candidates = Array.from({ length: 13 }, (_, index) => ({ id: `inventory-candidate-${index}`, name: `Candidate ${index}`, kind: "camera" as const,
          transport: "wifi_http_jpeg" as const, capabilities: ["image_capture" as const] }));
        const { panel } = await open(f, d);
        const inventory = panel.locator(".device-inventory");
        const paired = inventory.getByRole("region", { name: "已配对设备（与 Agent 拓扑分区）", exact: true });
        const candidates = inventory.getByRole("region", { name: "待确认候选（不能执行）", exact: true });
        await paired.locator('[data-device="inventory-speaker-0"]').waitFor();
        assert.equal(await paired.locator("[data-device]").count(), 10);
        assert.equal(await candidates.locator("[data-device]").count(), 10);
        await paired.getByText("匹配 27 / 27 台", { exact: true }).waitFor();
        const before = f.state.requests.length; const sockets = f.state.sockets.length;
        const next = paired.getByRole("button", { name: "下一页", exact: true });
        await next.focus(); await next.press("Enter");
        await paired.locator('[data-device="inventory-speaker-10"]').waitFor();
        await next.press("Enter");
        await paired.locator('[data-device="inventory-speaker-26"]').waitFor();
        assert.equal(await paired.locator("[data-device]").count(), 7);
        assert.equal(await next.isDisabled(), true);
        const search = inventory.getByRole("textbox", { name: "搜索设备名称、ID 或协议", exact: true });
        await search.fill("InVEntory-SPEAKER-12");
        await paired.locator('[data-device="inventory-speaker-12"]').waitFor();
        assert.equal(await paired.locator("[data-device]").count(), 1);
        await candidates.getByText("没有匹配结果，试试其他关键词。", { exact: true }).waitFor();
        await search.fill("does-not-exist");
        await paired.getByText("匹配 0 / 27 台", { exact: true }).waitFor();
        assert.equal(await panel.getByText("没有设备。目录读取不会扫描硬件。", { exact: true }).count(), 0);
        const clear = inventory.getByRole("button", { name: "清除设备筛选", exact: true });
        await clear.click(); await paired.locator('[data-device="inventory-speaker-0"]').waitFor();
        await paired.getByText("第 1 / 3 页", { exact: true }).waitFor();
        await inventory.getByRole("combobox", { name: "按设备能力筛选", exact: true }).click();
        await f.page.getByRole("option", { name: "image_capture", exact: true }).click();
        await paired.getByText("匹配 0 / 27 台", { exact: true }).waitFor();
        await candidates.getByText("匹配 13 / 13 台", { exact: true }).waitFor();
        await clear.click(); await paired.locator('[data-device="inventory-speaker-0"]').waitFor();
        assert.equal(f.state.requests.slice(before).some((r) => r.path.startsWith(base)), false, "All filters and page changes stay within the loaded snapshot");
        assert.deepEqual(writes(f), []);
        await fits(inventory);
        await paired.getByRole("button", { name: "下一页", exact: true }).click();
        await paired.locator('[data-device="inventory-speaker-10"]').waitFor();
        d.devices = d.devices.slice(0, 2); d.candidates = [];
        await refresh(panel).click();
        await paired.getByText("匹配 2 / 2 台", { exact: true }).waitFor();
        assert.equal(await paired.locator("[data-device]").count(), 2);
        assert.equal(await paired.getByRole("button", { name: "下一页", exact: true }).count(), 0, "A smaller snapshot cannot leave an empty out-of-range page");
        f.state.overrides.set(base, (_, fulfill) => fulfill(failure("inventory-read-failed", "unavailable"), 503));
        await refresh(panel).click(); await panel.getByText(/设备清单已过期/).waitFor();
        await search.fill("inventory-speaker-1");
        const item = paired.locator('[data-device="inventory-speaker-1"]'); await item.waitFor();
        assert.equal(await item.getByRole("button", { name: "解绑设备", exact: true }).isDisabled(), true, "Searching stale facts cannot grant execution rights");
        assert.deepEqual(writes(f), []);
        assert.equal(f.state.sockets.length, sockets);
        await fits(inventory); await item.scrollIntoViewIfNeeded();
        await f.screenshot(`devices-inventory-local-filter-${size.width}x${size.height}`);
        await runner.waitForSession(f.page, "a", { connected: true });
      } finally { await f.close(); }
    });
  }

  await runner.test("WebUI physical devices protocol and privacy guide is keyboard-readable before binding 390px", async () => {
    const f = await runner.fixture(false, viewport);
    try {
      const sockets = f.state.sockets.length;
      const panel = await visit(f);
      const guide = panel.locator(".device-support"); const toggle = guide.locator("summary");
      assert.match(await toggle.innerText(), /支持哪些设备.*隐私/);
      assert.equal(await guide.locator("ul").isVisible(), false);
      await toggle.focus(); await toggle.press("Enter");
      await guide.locator("ul").waitFor();
      const text = await guide.innerText();
      assert.match(text, /网关所在主机.*POSIX.*Windows.*unsupported/);
      assert.match(text, /蓝牙.*系统音频.*宿主音频后端.*原会话已登记/);
      assert.match(text, /Wi-Fi.*单个 HTTP\/JPEG 或 ONVIF.*不支持 RTSP.*密码或令牌/);
      assert.match(text, /Agent 和原会话.*逐次确认.*60 秒.*仅用一次.*人员知情/);
      await fits(guide); await guide.scrollIntoViewIfNeeded(); await f.screenshot("devices-support-390");
      await toggle.press("Space"); await guide.locator("ul").waitFor({state:"hidden"});
      assert.equal(await panel.getByRole("textbox").count(), 0);
      assert.deepEqual(f.state.requests.filter((r) => r.path.startsWith(base)), []);
      assert.deepEqual(writes(f), []);
      assert.equal(f.state.sockets.length, sockets);
      await runner.waitForSession(f.page, "a", {connected:true});
    } finally { await f.close(); }
  });

  await runner.test("WebUI physical devices disabled, closed and stale snapshots retain facts without authority 390px", async () => {
    const f = await runner.fixture(false, viewport);
    try {
      const d = deviceFixture(false); d.candidates = [];
      const camera = d.devices[0]; camera.runtime = {...camera.runtime,status:"unknown",lastError:{category:"unavailable",message:canary}};
      const grant = camera.record.grants[0];
      camera.record.grants = [{...grant,id:"legacy",agentId:undefined},{...grant,id:"another",sessionId:"b"},{...grant,id:"past",revokedAt:grant.grantedAt}];
      const {panel, image} = await open(f,d);
      await panel.getByText(/设备实验未启用.*experiments.deviceConnectivity.enabled/).waitFor();
      assert.ok(await panel.getByRole("button",{name:"主动发现"}).isDisabled());
      assert.ok(await image.getByRole("button",{name:"确认采集一帧"}).isDisabled());
      const facts = await image.innerText();
      for (const label of ["unknown", "unavailable", "活动 grant：1", "不生效", "machina · b · image_capture", "已撤销"]) assert.ok(facts.includes(label), label);
      assert.ok(!facts.includes(canary)); await fits(panel); await image.scrollIntoViewIfNeeded(); await f.screenshot("devices-disabled-390");
      d.enabled = true; await refresh(panel).click(); await runner.eventually(() => panel.getByRole("button",{name:"主动发现"}).isEnabled(), "enabled directory");
      assert.ok(await image.getByRole("button",{name:"确认采集一帧"}).isDisabled(),"撤销、旧主体和不同会话都不能授权");
      d.admissionClosed = true; d.enabled = false; await refresh(panel).click(); await panel.getByText(/服务已关闭准入/).waitFor();
      assert.ok(await image.getByRole("button",{name:"解绑设备"}).isDisabled());
      f.state.overrides.set(base,(_,fulfill)=>fulfill({...d,token:canary}));
      await refresh(panel).click(); await panel.getByText(/设备清单已过期/).waitFor(); await image.getByText("unknown").waitFor();
      assert.ok(!(await panel.innerText()).includes(canary));
      f.state.overrides.set(base,(_,fulfill)=>fulfill({...d,admissionClosed:false,devices:[]}));
      await refresh(panel).click(); await panel.getByText(/没有设备。目录读取不会扫描硬件/).waitFor();
      f.state.overrides.set(base,(_,fulfill)=>fulfill(failure("failed-read","unavailable"),503));
      await refresh(panel).click(); await panel.getByText(/设备清单已过期/).waitFor(); await panel.getByText(/没有设备。目录读取不会扫描硬件/).waitFor();
      assert.ok(!(await panel.innerText()).includes(canary)); assert.deepEqual(writes(f),[]);
    } finally { await f.close(); }
  });

  await runner.test("WebUI physical devices bounded discovery, pairing, grant, reconnect, revoke and remove 390px", async () => {
    const f = await runner.fixture(false, viewport); const pending = gate();
    try {
      const d = withAudio(); const device = d.devices.pop()!; const grant = device.record.grants[0]; device.record.grants = [];
      const {panel,dialog,audio} = await open(f,d);
      f.state.overrides.set(`${base}/discover`,async(_,fulfill)=>{
        await pending.wait; d.candidates = deviceFixture().candidates; await fulfill(success("discovered-one", {candidates:d.candidates}));
      });
      f.state.overrides.set(`${speaker}/pair`,(_,fulfill)=>{
        d.devices.push(device); d.candidates=[]; device.runtime={...device.runtime,status:"disconnected",requestId:"paired-one"}; return fulfill(success("paired-one",device));
      });
      f.state.overrides.set(`${speaker}/grants`,(_,fulfill)=>{device.record.grants=[grant];return fulfill(success("new-grant",device));});
      let connections=0;
      f.state.overrides.set(`${speaker}/connect`,(_,fulfill)=>{
        const id=`online-${++connections}`;device.runtime={...device.runtime,requestId:id,status:"connected"};return fulfill(success(id,device));
      });
      f.state.overrides.set(`${speaker}/disconnect`,(_,fulfill)=>{
        device.runtime={...device.runtime,requestId:"offline",status:"disconnected"};return fulfill(success("offline",device));
      });
      f.state.overrides.set(`${speaker}/revoke`,(_,fulfill)=>{grant.revokedAt=grant.grantedAt;return fulfill(success("revoked",device));});
      f.state.overrides.set(speaker,(_,fulfill)=>{d.devices.pop();return fulfill(success("removed",{removed:true}));});
      await panel.getByRole("button",{name:"主动发现"}).click();
      await dialog.getByText(/确认本次有界发现/).waitFor(); assert.ok(await confirm(dialog).isDisabled());
      await dialog.getByRole("textbox",{name:/发现范围/}).fill("fixture-local");
      await dialog.getByRole("spinbutton").fill("7"); await dialog.getByRole("spinbutton").press("Tab");
      assert.deepEqual(writes(f),[]); await confirm(dialog).click();
      await runner.eventually(()=>writes(f).length===1,"only the confirmed discovery was sent");
      const discovery = post(`${base}/discover`,{request:{transport:"bluetooth",scope:"fixture-local",durationSecs:7,maxResults:20},confirmed:true});
      assert.deepEqual(writes(f),[discovery]); await dialog.getByText(/pending：/).waitFor(); assert.ok(await confirm(dialog).isDisabled());
      pending.release(); await completed(panel,dialog,"discovered-one");
      await audio.getByRole("button",{name:"确认配对"}).click();
      await dialog.getByText(/fixture-speaker/).waitFor(); await dialog.getByText("物理设备（实验性）",{exact:true}).waitFor();
      assert.equal(await dialog.getByRole("checkbox").isChecked(),false); await closeDialog(f,"clean");
      assert.deepEqual(writes(f),[discovery]); await audio.getByRole("button",{name:"确认配对"}).click();
      await dialog.getByText(/配对及登录都不能替代/).waitFor(); assert.deepEqual(writes(f),[discovery]); await f.screenshot("devices-pair-390");
      await confirm(dialog).click(); await completed(panel,dialog,"paired-one"); await audio.getByText(/活动 grant：0/).waitFor();
      await audio.getByRole("button",{name:"授权能力"}).click(); assert.ok(await confirm(dialog).isDisabled());
      await dialog.getByRole("checkbox").check(); await confirm(dialog).click(); await completed(panel,dialog,"new-grant");
      await audio.getByText(/machina · a · audio_output/).waitFor(); const play=audio.getByRole("button",{name:"播放登记音频"}); assert.ok(await play.isDisabled());
      for (const [name, id, status] of [[/^连\s*接$/,"online-1","connected"],[/^断\s*开$/,"offline","disconnected"],[/^连\s*接$/,"online-2","connected"]] as const) {
        await audio.getByRole("button",{name}).click(); await completed(panel,dialog,id); await audio.getByText(status,{exact:true}).waitFor();
        await runner.eventually(()=>refresh(panel).isEnabled(),"post-command refresh settled"); assert.equal(await play.isEnabled(),status==="connected");
      }
      await audio.getByRole("button",{name:"撤销授权"}).click(); await dialog.getByText(/所有 Agent、所有会话/).waitFor(); await confirm(dialog).click();
      await completed(panel,dialog,"revoked"); await audio.getByText("已撤销",{exact:true}).waitFor(); assert.ok(await play.isDisabled());
      await audio.getByRole("button",{name:"解绑设备"}).click(); await confirm(dialog).click(); await completed(panel,dialog,"removed"); await audio.waitFor({state:"detached"});
      assert.deepEqual(writes(f),[discovery,post(`${speaker}/pair`,{...who,capabilities:[],confirmed:true}),post(`${speaker}/grants`,{...who,capabilities:["audio_output"],confirmed:true}),
        post(`${speaker}/connect`),post(`${speaker}/disconnect`),post(`${speaker}/connect`),post(`${speaker}/revoke`),{...post(speaker),method:"DELETE"}]);
    } finally { pending.release(); await f.close(); }
  });

  await runner.test("WebUI physical devices playback needs a complete matching receipt and shows failed or unsupported results 390px", async () => {
    const f=await runner.fixture(false,viewport);
    try {
      const d=withAudio(); const {panel,dialog,audio,agent}=await open(f,d);
      const play=audio.getByRole("button",{name:"播放登记音频"}); const path=`${speaker}/actions/audio-play`;
      await agent.fill("other"); assert.ok(await play.isDisabled()); await agent.fill("machina");
      const asset=".exmachina/outbox/voice.wav";
      const expected: {method:string;path:string;body:unknown;workspace?:string}[]=[];
      for (const [id,status,body,label] of [
        ["unavailable-audio",503,failure("unavailable-audio","unavailable"),"failed："],
        ["unsupported-audio",501,failure("unsupported-audio","unsupported"),"unsupported："],
        ["accepted-audio",202,audioReceipt("accepted-audio"),"unknown："],
        ["wrong-audio",200,{...audioReceipt("other"),requestId:"wrong-audio"},"unknown："],
        ["complete-audio",200,audioReceipt("complete-audio"),"succeeded："],
      ] as const) {
        f.state.overrides.set(path,(_,fulfill)=>fulfill(body,status));
        await play.click(); await dialog.getByText(/没有设备完成回执不算播放完成/).waitFor();
        assert.ok(await confirm(dialog).isDisabled()); const field=dialog.getByRole("textbox"); await field.fill(asset);
        assert.deepEqual(writes(f),expected); await confirm(dialog).click(); expected.push(post(path,{...who,asset}));
        if (id==="complete-audio") await completed(panel,dialog,id);
        else {
          const result=dialog.getByTestId("device-result").filter({hasText:id}); await result.getByText(new RegExp(label)).waitFor();
          assert.ok(!(await dialog.innerText()).includes(canary)); assert.equal(await field.inputValue(),asset); assert.ok(await confirm(dialog).isDisabled());
          await fits(dialog); if(id==="wrong-audio") await f.screenshot("devices-playback-unknown-390");
          if(id==="wrong-audio"){
            const deviceDialog=f.page.locator(".device-dialog");
            const readAgain=deviceDialog.getByRole("button",{name:"显式重读设备清单",exact:true});
            const [response] = await Promise.all([
              f.page.waitForResponse((response) => new URL(response.url()).pathname === "/api/nexus/devices"
                && response.request().method() === "GET"),
              readAgain.click(),
            ]);
            assert.equal(response.status(),200); assert.equal(response.request().headers()["x-exm-workspace"],workspace);
            await readAgain.waitFor({state:"detached"});
            await deviceDialog.getByText(/旧草稿仅供核对/).waitFor();
            assert.equal(await deviceDialog.getByRole("textbox").inputValue(),asset);assert.ok(await confirm(deviceDialog).isDisabled());
            assert.deepEqual(writes(f),expected);
          }
          await closeDialog(f,"keep");
          assert.equal(await f.page.locator(".device-dialog").getByRole("textbox").inputValue(),asset,"Unknown outcome retains the original draft after the first close attempt");
          if(id==="wrong-audio"){
            assert.ok(await confirm(f.page.locator(".device-dialog")).isDisabled());
          }
          await closeDialog(f,"discard"); await refresh(panel).click(); await runner.eventually(()=>play.isEnabled(),"read permits a new user decision");
        }
        assert.deepEqual(writes(f),expected);
      }
    } finally {await f.close();}
  });

  for (const capture of [false,true]) await runner.test(`WebUI physical devices ${capture?"single frame":"audio"} privacy and cancellation select one active request 390px`,async()=>{
    const f=await runner.fixture(false,viewport); const pending=gate(); const authorized=gate();
    try {
      const d=withAudio(); const {panel,dialog,image,audio}=await open(f,d);
      const deviceId=capture?"fixture-camera":"fixture-speaker";
      const path=capture?`${camera}/actions/camera-capture`:`${speaker}/actions/audio-play`;
      const confirmation=`${camera}/camera-confirmation`;
      const active:DeviceActiveRequest={...who,deviceId,requestId:"selected-activity",capability:capture?"image_capture":"audio_output",cancellationRequested:false};
      const cancelPath=`${base}/${deviceId}/actions/${active.requestId}/cancel`;
      f.state.overrides.set(confirmation,async(_,fulfill)=>{
        f.emit("device.audit",{requestId:"my-confirmation",deviceId,sessionId:"a",action:"camera.confirm"});
        await authorized.wait; await fulfill(success("my-confirmation",{confirmationPending:true,oneUse:true,expiresInSecs:60}));
      });
      let entered=false;
      f.state.overrides.set(path,async(_,fulfill)=>{
        entered=true; await pending.wait; d.activeRequests=[]; await fulfill(failure(active.requestId,"cancelled"),409);
      });
      f.state.overrides.set(cancelPath,(_,fulfill)=>fulfill(success("cancel-only",{cancellationRequested:true,stopped:false})));
      const trigger=(capture?image:audio).getByRole("button",{name:capture?"确认采集一帧":"播放登记音频"});
      await trigger.focus(); await trigger.press("Enter"); if (!capture) await dialog.getByRole("textbox").fill("voice.wav");
      await dialog.getByText(capture?/仅确认此设备/:/只播放本会话/).waitFor(); assert.deepEqual(writes(f),[]);
      await confirm(dialog).click();
      if(capture){
        await runner.eventually(()=>f.page.evaluate(async(url)=>{const {useExm}=await import(url) as typeof import("../../webui/src/store");return useExm.getState().deviceVersion>0;},runner.storeUrl(f.page)),"own confirmation event observed before response");
        assert.deepEqual(writes(f),[post(confirmation,{...who,confirmed:true})]); authorized.release();
      }
      await runner.eventually(()=>entered,"original action reached the isolated HTTP boundary"); await dialog.getByText(/pending：/).waitFor();
      await dialog.getByText(capture?/请确保画面中人员知情/:/附近的人可能听到音频/).waitFor();
      if(capture) await dialog.getByText(/一次性确认已签发.*my-confirmation/).waitFor();
      const read=dialog.getByRole("button",{name:"读取当前活动"}); await read.click(); await dialog.getByText(/未读到匹配活动/).waitFor();
      assert.equal(await dialog.getByText(/已请求取消/).count(),0);
      d.activeRequests=[active,{...active,requestId:"not-selected"},{...active,requestId:"wrong-session",sessionId:"b"},
        {...active,requestId:"wrong-agent",agentId:"someone"},{...active,requestId:"wrong-device",deviceId:"elsewhere"},
        {...active,requestId:"wrong-capability",capability:capture?"audio_output":"image_capture"}];
      await read.click(); const selected=dialog.locator('[data-activity="selected-activity"]'); await selected.waitFor();
      assert.equal(await dialog.locator("[data-activity]").count(),2); await fits(dialog);
      const cancel=selected.getByRole("button",{name:"请求取消此会话活动"}); await cancel.focus(); await cancel.press("Enter");
      await dialog.getByText(/selected-activity · 已请求取消，不代表设备已确认停止。 · cancel-only/).waitFor();
      assert.ok(await cancel.isDisabled()); assert.equal(await panel.getByText(/succeeded：/).count(),0); await f.screenshot(`devices-cancel-${capture?"camera":"audio"}-390`);
      pending.release(); await dialog.getByText(/failed：/).waitFor(); await dialog.getByText(/selected-activity · cancelled/).waitFor();
      assert.ok(await confirm(dialog).isDisabled()); assert.ok(!(await dialog.innerText()).includes(canary));
      assert.deepEqual(writes(f),[...(capture?[post(confirmation,{...who,confirmed:true})]:[]),post(path,capture?who:{...who,asset:"voice.wav"}),post(cancelPath,who)]);
    } finally { authorized.release();pending.release();await f.close(); }
  });

  await runner.test("WebUI physical devices reject stale health and foreign camera confirmation across session ABA 390px",async()=>{
    const f=await runner.fixture(false,viewport);const healthGate=gate();const confirmationGate=gate();
    try {
      const {panel,dialog,image}=await open(f,deviceFixture());
      const start=image.getByRole("button",{name:"确认采集一帧"}); await start.click();
      let waiting=false;let settled=false;
      f.state.overrides.set("/health",async(_,fulfill)=>{
        if(!waiting){waiting=true;await healthGate.wait;try{await fulfill(health);}catch{/* 已撤回的 GET 不代表已交付。 */}finally{settled=true;}return;}
        await fulfill(health);
      });
      await confirm(dialog).click();await runner.eventually(()=>waiting,"waiting for action health check");
      for(const id of ["b","a"]){await runner.selectSession(f.page,id);await runner.waitForSession(f.page,id,{connected:true});}
      healthGate.release();await runner.eventually(()=>settled,"original health response released");
      await dialog.getByText(/请显式重读/).waitFor(); assert.ok(await confirm(dialog).isDisabled());assert.deepEqual(writes(f),[]);
      await closeDialog(f);await refresh(panel).click();await start.click();
      const path=`${camera}/camera-confirmation`; let sent=false;
      f.state.overrides.set(path,async(_,fulfill)=>{sent=true;await confirmationGate.wait;await fulfill(success("original",{confirmationPending:true,oneUse:true,expiresInSecs:60}));});
      await confirm(dialog).click();await runner.eventually(()=>sent,"camera confirmation only");
      f.emit("device.audit",{requestId:"other",sessionId:"a",deviceId:"fixture-camera",action:"camera.confirm"});
      await runner.eventually(()=>f.page.evaluate(async(url)=>{const {useExm}=await import(url) as typeof import("../../webui/src/store");return useExm.getState().deviceConfirmation?.request==="other";},runner.storeUrl(f.page)),"foreign confirmation invalidated the decision");
      confirmationGate.release(); await dialog.getByText(/unknown：/).waitFor(); assert.ok(await confirm(dialog).isDisabled());
      await closeDialog(f,"discard"); await refresh(panel).click(); await runner.eventually(()=>start.isEnabled(),"explicit read after invalidation");
      assert.deepEqual(writes(f),[post(path,{...who,confirmed:true})]);
    } finally { healthGate.release();confirmationGate.release();await f.close(); }
  });

  await runner.test("WebUI physical devices reconnect retires an unsent camera decision even after an identical reread 390px", async () => {
    const f = await runner.fixture(false, viewport);
    try {
      const { dialog, image } = await open(f, deviceFixture());
      const start = image.getByRole("button", { name: "确认采集一帧" });
      await start.click();
      assert.ok(await confirm(dialog).isEnabled());
      const prior = f.state.sockets.length;
      await f.state.sockets.at(-1)!.close({ code: 1012, reason: "device fixture reconnect" });
      await dialog.getByText(/请显式重读/).waitFor();
      assert.ok(await confirm(dialog).isDisabled());
      await runner.eventually(() => f.state.sockets.length > prior, "The original session established a new subscription");
      await runner.waitForSession(f.page, "a", { connected: true });
      const devicePaths = () => f.state.requests.filter((r) => r.path.startsWith(base)).map(({ path, method, workspace }) => ({ path, method, workspace }));
      const get = { path: base, method: "GET", workspace };
      assert.deepEqual(devicePaths(), [get], "No unsolicited directory read, confirmation or capture after reconnect");
      assert.ok(await confirm(dialog).isDisabled());
      await dialog.getByRole("button", { name: "显式重读设备清单" }).click();
      await dialog.getByText(/旧草稿仅供核对/).waitFor();
      assert.ok(await confirm(dialog).isDisabled(), "An identical directory cannot refresh a previous decision");
      await closeDialog(f);
      await start.click();
      assert.ok(await confirm(dialog).isEnabled(), "A new user decision can be made from the read-back directory");
      await closeDialog(f, "clean");
      assert.deepEqual(devicePaths(), [get, get]); assert.deepEqual(writes(f), []);
    } finally { await f.close(); }
  });

  await runner.test("WebUI physical devices disconnect after camera confirmation never triggers a capture on reconnect 390px", async () => {
    const f = await runner.fixture(false, viewport); const pending = gate();
    try {
      const { dialog, image } = await open(f, deviceFixture());
      const path = `${camera}/camera-confirmation`;
      let sent = false; let settled = false;
      f.state.overrides.set(path, async (_, fulfill) => {
        sent = true; await pending.wait;
        try { await fulfill(success("late-confirmation", { confirmationPending: true, oneUse: true, expiresInSecs: 60 })); }
        catch { /* The browser may have already aborted the request. */ }
        finally { settled = true; }
      });
      await image.getByRole("button", { name: "确认采集一帧" }).click(); await confirm(dialog).click();
      await runner.eventually(() => sent, "The user sent only the original camera confirmation");
      const prior = f.state.sockets.length;
      await f.state.sockets.at(-1)!.close({ code: 1012, reason: "camera confirmation in flight" });
      await dialog.getByText(/unknown：/).waitFor();
      await runner.eventually(() => f.state.sockets.length > prior, "The camera form survived a real socket reconnect");
      await runner.waitForSession(f.page, "a", { connected: true });
      pending.release(); await runner.eventually(() => settled, "Late confirmation has settled");
      await dialog.getByRole("button", { name: "显式重读设备清单" }).click();
      await dialog.getByText(/旧草稿仅供核对/).waitFor();
      assert.ok(await confirm(dialog).isDisabled()); assert.deepEqual(writes(f), [post(path, { ...who, confirmed: true })]);
    } finally { pending.release(); await f.close(); }
  });

  await runner.test("WebUI physical devices topology isolates same-id remote links, grants and deletion 390px",async()=>{
    const f=await runner.fixture(false,viewport);
    try {
      const d=deviceFixture();d.candidates=[];
      const remote={id:"fixture-camera",name:"内存摄像头",kind:"custom",enabled:true};
      const edges=[{linkId:remote.id,agentId:"machina",agentName:"远程绑定成员"}];
      let graphMode: "valid" | "failure" | "legacy" | "malformed" = "valid"; let scoped=0;
      f.state.overrides.set("/nexus/graph",(route,fulfill)=>{
        const allowed=route.request().headers()["x-exm-workspace"]===workspace;if(allowed) scoped++;
        if (graphMode === "failure") return fulfill({error:canary},503);
        if (graphMode === "legacy") return fulfill({nodes:[remote],edges});
        return fulfill({nodes:[remote],edges,deviceNodesAvailable:allowed,deviceNodes:allowed?d.devices.map((item)=>graphMode==="malformed"?{...deviceNode(item),token:canary}:deviceNode(item)):[]});
      });
      f.state.overrides.set("/nexus/links",(_,fulfill)=>fulfill({links:[remote]}));
      f.state.overrides.set(camera,(_,fulfill)=>{d.devices=[];return fulfill(success("remove-camera",{removed:true}));});
      const {panel,dialog,image}=await open(f,d);const pane=f.page.locator(".nexus-panel");const topology=f.page.getByTestId("device-topology");
      const agent=pane.locator(".nexus-topo-canvas").getByRole("button",{name:remote.name,exact:true});
      const inspectRemote=async()=>{
        assert.equal(await pane.locator(".topo-edge").count(),1);assert.equal(await pane.locator(".topo-node").count(),1);
        if(await agent.getAttribute("aria-pressed")==="false"){await agent.focus();await agent.press("Enter");}
        await pane.locator(".topo-detail-edges").getByText("远程绑定成员",{exact:true}).waitFor();
        assert.equal(await pane.locator(".topo-detail-edges .topo-edge-row").count(),1);
      };
      const detail=topology.locator("details");await detail.locator("summary").click();await detail.getByText(/machina · a · image_capture/).waitFor();
      assert.match(await detail.innerText(),/内存摄像头 · fixture-camera · connected/);assert.equal(await detail.getByRole("button").count(),0);
      await inspectRemote();await fits(topology);await topology.scrollIntoViewIfNeeded();await f.screenshot("devices-topology-390");
      const reload = pane.locator(".page-toolbar").getByRole("button",{name:"刷新",exact:true});
      graphMode="failure"; await reload.click();
      await pane.locator('[data-read-state="stale"]').waitFor(); assert.ok(!(await pane.innerHTML()).includes(canary));
      await detail.getByText(/machina · a · image_capture/).waitFor(); await inspectRemote();
      graphMode="legacy"; await reload.click(); await topology.getByText(/此网关未提供设备拓扑/).waitFor();
      assert.equal(await detail.count(),0); await inspectRemote();
      graphMode="malformed"; await reload.click();
      await topology.getByText(/设备拓扑不可用/).waitFor();assert.equal(await detail.count(),0);assert.ok(!(await pane.innerHTML()).includes(canary));await inspectRemote();
      graphMode="valid";const tab=(name:string)=>pane.locator(".page-toolbar .ant-segmented-item").filter({hasText:name});
      await tab("列表").click(); await pane.locator(".nexus-link-card").getByText(remote.id,{exact:true}).waitFor();
      assert.equal(await pane.locator(".nexus-link-card").count(),1);await panel.getByText("物理设备（实验性）",{exact:true}).waitFor();
      await tab("拓扑").click();await detail.waitFor();await inspectRemote();const before=scoped;
      await image.getByRole("button",{name:"解绑设备"}).click();await dialog.getByText(/不会修改远程 Agent 绑定边/).waitFor();assert.deepEqual(writes(f),[]);
      await confirm(dialog).click();await completed(panel,dialog,"remove-camera");await topology.getByText(/此项目没有已配对设备/).waitFor();
      assert.ok(scoped>before);await image.waitFor({state:"detached"});await inspectRemote();
      await tab("列表").click();await pane.locator(".nexus-link-card").getByText(remote.id,{exact:true}).waitFor();
      assert.equal(await pane.locator(".nexus-link-card").count(),1);await panel.getByText("物理设备（实验性）",{exact:true}).waitFor();
      assert.deepEqual(writes(f),[{...post(camera),method:"DELETE"}]);
    } finally {await f.close();}
  });
}
