import type { ConnectionDirectoryRecord } from "../../api/nexus";

/** 原页面只认识本机配置槽。远端同名账户、子资源及消失的旧来源不能按短 ID 定位。 */
export function localSourceAction({ kind, sourceRef: source, sourceEditTarget: edit, readiness }: ConnectionDirectoryRecord) {
  const { authorityId, accountId, projectId } = source.scope;
  if (accountId !== "local_configuration" || projectId != null || source.subresourceId != null
    || edit.sourceId !== source.sourceId || readiness.reasons.some((reason) => ["duplicate_source_id", "source_unavailable"].includes(reason))) return null;
  if (source.kind === "nexus" && kind === "external_agent" && authorityId === "core.nexus.links" && edit.surface === "nexus_links"
    && /^[a-zA-Z0-9_-]{1,48}$/.test(edit.sourceId)) return "nexus.catalogOpenSource";
  if (source.kind === "plugin" && kind === "software" && authorityId === "core.plugins" && edit.surface === "plugins"
    && pluginSourceFromHash(pluginSourceRoute(edit.sourceId)) === edit.sourceId) return "nexus.catalogOpenPluginSource";
  if (source.kind === "device" && kind === "device" && authorityId === "core.devices"
    && ["device_pairing", "device_registration"].includes(edit.surface)) return "nexus.catalogOpenDevice";
  return null;
}

/** Local, allowlisted source-management routes. Never accept a URL or execution target. */
export function pluginSourceRoute(sourceId: string): string {
  return `#/plugins/source/${encodeURIComponent(sourceId)}`;
}

export function pluginSourceFromHash(hash: string): string | null {
  const match = /^#\/plugins\/source\/([^/]+)$/.exec(hash);
  if (!match) return null;
  try {
    const id = decodeURIComponent(match[1]);
    return id.length > 0 && id.length <= 256 && !/[/\\?#]/.test(id)
      && !Array.from(id).some((char) => char.charCodeAt(0) <= 31 || char.charCodeAt(0) === 127)
      && id !== "." && id !== ".." ? id : null;
  } catch { return null; }
}
