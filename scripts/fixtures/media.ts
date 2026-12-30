/** 仅供离线开发回归；不是生产连接器、真实发布或验收证据。 */
import type { MediaArtifact, MediaInventory, MediaRecord } from "../../client/src/api/media";

export const mediaWorkspace = "/fixtures/media-project";
export const mediaSession = "media-original";
export function mediaArtifact(): MediaArtifact {
  return { schemaVersion: 1, id: "a".repeat(64), sourceSession: mediaSession, taskId: "media-task", projectRoot: mediaWorkspace,
    path: ".exmachina/outbox/result.txt", kind: "document", mimeType: "text/plain; charset=utf-8", bytes: 13,
    sha256: "b".repeat(64), validation: "utf8_structure_checked_not_content_reviewed", previewCapability: "download_only", durationMs: null };
}
export function mediaRecord(): MediaRecord {
  return { id: "delivery-fixture", revision: 1, sourceSession: mediaSession, projectRoot: mediaWorkspace, taskId: "media-task", taskGeneration: 1,
    requestId: "media-explicit-request", artifact: mediaArtifact(), connectorId: "fixture-connector", connectorRevision: 1, connectorFingerprint: "c".repeat(64),
    accountRef: "explicit-account", targetRef: "explicit-target", action: "publish", caption: "仅供夹具核对的正文", fingerprint: "d".repeat(64),
    decision: null, state: "awaiting_user_confirmation", attempts: 0, remoteId: null, receipt: null, obstacle: null, updatedAt: "2026-12-03T00:00:00Z" };
}
export function mediaFixture(): MediaInventory {
  return { schemaVersion: 1, status: { schemaVersion: 1, admissionClosed: false, readable: true, exclusiveOwner: true, taskId: "media-task", taskStopped: false, retryAutomatically: false },
    artifacts: [{ status: "registered_not_revalidated", artifact: mediaArtifact(), observed: false, played: false, published: false }],
    deliveries: [mediaRecord()], connectors: [{ id: "fixture-connector", projectRoot: mediaWorkspace, sessions: [mediaSession], bindingFingerprint: "e".repeat(64),
      displayName: "离线夹具连接器", actions: ["publish"], targets: [{ accountRef: "explicit-account", targetRef: "explicit-target" }], status: "ready" }] };
}
