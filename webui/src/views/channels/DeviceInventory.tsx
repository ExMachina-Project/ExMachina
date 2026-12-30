/** 只过滤已明确读取的内存快照。翻页/搜索不是刷新，更不是设备授权。 */
import React, { useMemo, useState } from "react";
import { Button, Input, Select, Typography } from "antd";
import type { DeviceCandidate, DeviceCapability, DeviceDirectory, DeviceSnapshot } from "../../api/devices";
import { useT } from "../../i18n/core";

const PAGE_SIZE = 10;

function DevicePage<T>({ title, items, total, source, render }: {
  title: string; items: T[]; total: number; source: DeviceDirectory;
  render: (item: T) => React.ReactNode;
}): React.ReactElement {
  const t = useT();
  const [position, setPosition] = useState({ source, page: 1 });
  const pages = Math.max(1, Math.ceil(items.length / PAGE_SIZE));
  // 新快照或筛选立即从第一页开始，不能先绘制旧页再在effect里修正。
  const page = position.source === source ? Math.min(position.page, pages) : 1;
  const move = (next: number) => setPosition({ source, page: next });
  return <section className="device-inventory-section" aria-label={title}>
    <Typography.Title level={5}>{title}</Typography.Title>
    <p className="dim" role="status">{t("devices.matchCount", { matches: items.length, total })}</p>
    {items.slice((page - 1) * PAGE_SIZE, page * PAGE_SIZE).map(render)}
    {total > 0 && items.length === 0 && <p>{t("ux.noResults")}</p>}
    {pages > 1 && <div className="device-pagination" role="group" aria-label={title}>
      <Button disabled={page === 1} onClick={() => move(page - 1)}>{t("devices.previousPage")}</Button>
      <span role="status" aria-live="polite">{t("devices.page", { page, pages })}</span>
      <Button disabled={page === pages} onClick={() => move(page + 1)}>{t("devices.nextPage")}</Button>
    </div>}
  </section>;
}

export function DeviceInventory({ data, renderDevice }: {
  data: DeviceDirectory;
  renderDevice: (device: DeviceCandidate, paired?: DeviceSnapshot) => React.ReactNode;
}): React.ReactElement {
  const t = useT();
  const [search, setSearch] = useState("");
  const [capability, setCapability] = useState<DeviceCapability>();
  const query = search.trim().toLocaleLowerCase();
  const filterKey = JSON.stringify([query, capability]);
  const filtered = useMemo(() => {
    const matches = (item: DeviceCandidate) => (!capability || item.capabilities.includes(capability))
      && `${item.name} ${item.id} ${item.transport}`.toLocaleLowerCase().includes(query);
    return { candidates: data.candidates.filter(matches), devices: data.devices.filter((item) => matches(item.record)) };
  }, [data, query, capability]);
  return <div className="device-inventory">
    <div className="page-toolbar" role="group" aria-label={t("devices.filter")}>
      <Input allowClear aria-label={t("devices.search")} placeholder={t("devices.search")} maxLength={256} value={search} onChange={(event) => setSearch(event.target.value)} />
      <Select<DeviceCapability> allowClear virtual={false} aria-label={t("devices.filterCapability")} placeholder={t("devices.filterCapability")} value={capability}
        onChange={setCapability} options={["audio_output", "image_capture"].map((value) => ({ value, label: value }))} />
      <Button disabled={!search && !capability} onClick={() => { setSearch(""); setCapability(undefined); }}>{t("devices.clearFilters")}</Button>
    </div>
    <p className="dim">{t("devices.filterHint")}</p>
    <DevicePage key={`candidates:${filterKey}`} title={t("devices.candidates")} items={filtered.candidates} total={data.candidates.length}
      source={data} render={(item) => renderDevice(item)} />
    <DevicePage key={`paired:${filterKey}`} title={t("devices.paired")} items={filtered.devices} total={data.devices.length}
      source={data} render={(item) => renderDevice(item.record, item)} />
    {!data.devices.length && !data.candidates.length && <p>{t("devices.empty")}</p>}
  </div>;
}
