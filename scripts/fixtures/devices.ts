import type { DeviceDirectory, DeviceSnapshot, PhysicalDeviceNode } from "../../client/src/api/devices";

/** 纯内存设备目录，不含可连接端点、凭据或真实硬件。 */
export function deviceFixture(enabled = true): DeviceDirectory {
  return {
    experimental: true, enabled, admissionClosed: false,
    devices: [{ record: { id:"fixture-camera", name:"内存摄像头", transport:"wifi_http_jpeg", kind:"camera",
      adapterId:"fixture-snapshot", capabilities:["image_capture"], enabled:true,
      grants:[{ id:"fixture-grant", deviceId:"fixture-camera", agentId:"machina", sessionId:"a", capabilities:["image_capture"], grantedAt:"2026-12-03T00:00:00Z" }] },
      runtime:{status:"connected",updatedAt:"2026-12-03T00:00:00Z"} }],
    candidates:[{ id:"fixture-speaker", name:"内存音响", transport:"bluetooth", kind:"speaker", capabilities:["audio_output"] }],
    adapters:[{id:"fixture-snapshot",apiVersion:1,available:true,status:"connected",transports:["wifi_http_jpeg"],capabilities:["image_capture"]}],
    activeRequests:[],
  };
}

export function pairedSpeaker(): DeviceSnapshot {
  return {
    record: { ...deviceFixture().candidates[0], enabled: true, adapterId: "fixture-bt", grants: [{
      id: "audio-grant", deviceId: "fixture-speaker", agentId: "machina", sessionId: "a", capabilities: ["audio_output"], grantedAt: "2026-12-03T00:00:00Z",
    }] },
    runtime: { status: "connected", requestId: "connect", updatedAt: "2026-12-03T00:00:00Z" },
  };
}

export function deviceNode({ record, runtime }: DeviceSnapshot): PhysicalDeviceNode {
  return { nodeType: "physical_device", experimental: true, deviceId: record.id, name: record.name, deviceKind: record.kind,
    capabilities: record.capabilities, status: runtime.status, enabled: record.enabled, grants: record.grants };
}

export function audioReceipt(requestId: string) {
  return { experimental: true, requestId, status: "succeeded", imageCount: 0, stagedForSession: "a",
    summary: JSON.stringify({ requestId, deviceId: "fixture-speaker", status: "connected", activityComplete: true, bytes: 46, summary: "内存回执" }) };
}
