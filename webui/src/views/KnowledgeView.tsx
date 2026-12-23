/**
 * 知识库视图：实例级共享知识的清单 / 检索 / 新增 / 删除
 * 与记忆的分工：记忆 = 本组经历（分区隔离）；知识 = 全智能体通用客观结论
 */
import React, { useRef, useState } from "react";
import {
  Button,
  Card,
  Input,
  List,
  message,
  Modal,
  Popconfirm,
  Space,
  Tag,
  Tooltip,
} from "antd";
import { BrandEmpty } from "../components/BrandEmpty";
import {
  BookOutlined,
  DeleteOutlined,
  PlusOutlined,
  ReloadOutlined,
  SearchOutlined,
} from "@ant-design/icons";
import { api } from "../api";
import { PageHeader } from "../components/PageHeader";
import { useT } from "../i18n/core";
import { ReadState, ScopeBadge } from "../components/PageState";
import { useReadResource } from "../hooks/useReadResource";
import { confirmDiscard, useUnsavedChanges } from "../settingsNavigation";

export function KnowledgeView(): React.ReactElement {
  const t = useT();
  const [query, setQuery] = useState("");
  const [appliedQuery, setAppliedQuery] = useState("");
  const resource = useReadResource(`knowledge:${appliedQuery}`, () => api.listKnowledge({ q: appliedQuery || undefined, limit: 50 }));
  const entries = resource.data?.items ?? [];
  const reload = resource.refresh;
  // 新增弹窗
  const [adding, setAdding] = useState(false);
  const [addTitle, setAddTitle] = useState("");
  const [addBody, setAddBody] = useState("");
  const [addTags, setAddTags] = useState("");
  const [saving, setSaving] = useState(false);
  const pending = useRef(false);
  const dirty = adding && Boolean(addTitle || addBody || addTags);
  useUnsavedChanges(dirty, saving);
  const doSearch = () => { if (appliedQuery === query.trim()) void reload(); else setAppliedQuery(query.trim()); };

  const doAdd = async () => {
    if (pending.current) return;
    if (!addTitle.trim() || !addBody.trim()) {
      message.warning(t("knowledge.addRequired"));
      return;
    }
    pending.current = true; setSaving(true);
    try {
      const tags = addTags
        .split(",")
        .map((s) => s.trim())
        .filter(Boolean);
      const r = await api.addKnowledge({ title: addTitle.trim(), body: addBody.trim(), tags });
      message.success(
        r.deduped ? t("knowledge.addDeduped", { id: r.entry.id }) : t("knowledge.added"),
      );
      setAdding(false);
      setAddTitle("");
      setAddBody("");
      setAddTags("");
      void reload();
    } catch (e) {
      message.error(String(e));
    } finally {
      pending.current = false;
      setSaving(false);
    }
  };

  return (
    <div className="memory-wrap scope-managed-page knowledge-pane">
      <PageHeader en="KNOWLEDGE BASE" title={t("nav.knowledge")} desc={t("knowledge.desc")} scope={<ScopeBadge source="instance">{t("scope.instanceHint")}</ScopeBadge>} />
      <ReadState loading={resource.loading} hasData={Boolean(resource.data)} error={resource.error} onRetry={() => void reload()} />
      <Card
        size="small"
        className="memory-card"
        title={t("knowledge.searchCard")}
        extra={
          <Space size={[6, 6]}>
            <Button size="small" icon={<ReloadOutlined />} onClick={() => void reload()}>
              {t("common.refresh")}
            </Button>
            <Button size="small" type="primary" icon={<PlusOutlined />} onClick={() => setAdding(true)}>
              {t("knowledge.add")}
            </Button>
          </Space>
        }
      >
        <Space.Compact style={{ width: "100%" }}>
          <Input
            value={query}
             allowClear aria-label={t("knowledge.searchPh")}
             onChange={(e) => { setQuery(e.target.value); if (!e.target.value) setAppliedQuery(""); }}
            placeholder={t("knowledge.searchPh")}
            onPressEnter={() => void doSearch()}
          />
          <Button
            type="primary"
            icon={<SearchOutlined />}
            loading={resource.loading}
            onClick={() => void doSearch()}
          >
            {t("knowledge.search")}
          </Button>
        </Space.Compact>
        <List
          className="memory-hits"
          size="small"
          dataSource={entries}
          pagination={{ pageSize: 10, hideOnSinglePage: true }}
          locale={{ emptyText: resource.error ? t("read.failed") : resource.loading ? t("read.loading") : <BrandEmpty description={appliedQuery ? t("ux.noResults") : t("knowledge.empty")} /> }}
          renderItem={(e) => (
            <List.Item
              actions={[
                <Popconfirm
                  key="del"
                  title={t("knowledge.delConfirm")}
                  onConfirm={async () => {
                    try {
                      await api.deleteKnowledge(e.id);
                      void reload();
                    } catch (err) {
                      message.error(String(err));
                    }
                  }}
                >
                  <Button size="small" type="text" danger aria-label={`${t("common.delete")} · ${e.title}`} icon={<DeleteOutlined />} />
                </Popconfirm>,
              ]}
            >
              <Space orientation="vertical" size={0} style={{ width: "100%" }}>
                <Space wrap>
                  <BookOutlined />
                  <b>{e.title}</b>
                  <Tag>hits {e.hits}</Tag>
                  <Tooltip title={`${t("knowledge.source")}: ${e.sourceAgent}`}>
                    <span className="memory-reason">{e.sourceAgent}</span>
                  </Tooltip>
                  {e.tags.map((tg) => (
                    <Tag key={tg}>{tg}</Tag>
                  ))}
                </Space>
                <details><summary>{e.body.slice(0, 160)}</summary><div className="page-full-text">{e.body}</div></details>
                <span className="memory-reason">
                  {e.id} · {e.updatedAt}
                </span>
              </Space>
            </List.Item>
          )}
        />
      </Card>

      <Modal
        title={t("knowledge.addTitle")}
        open={adding}
        onCancel={() => { if (!saving) confirmDiscard(dirty, () => setAdding(false)); }}
        onOk={() => void doAdd()}
        confirmLoading={saving}
        okText={t("common.save")}
        cancelText={t("common.cancel")}
        destroyOnHidden
      >
        <Space orientation="vertical" style={{ width: "100%" }}>
          <div>
            <div className="dim">{t("knowledge.fieldTitle")}</div>
            <Input
              value={addTitle}
              onChange={(e) => setAddTitle(e.target.value)}
              maxLength={200}
              placeholder={t("knowledge.titlePh")}
            />
          </div>
          <div>
            <div className="dim">{t("knowledge.fieldBody")}</div>
            <Input.TextArea
              value={addBody}
              onChange={(e) => setAddBody(e.target.value)}
              rows={8}
              maxLength={8000}
              placeholder={t("knowledge.bodyPh")}
            />
          </div>
          <div>
            <div className="dim">{t("knowledge.fieldTags")}</div>
            <Input
              value={addTags}
              onChange={(e) => setAddTags(e.target.value)}
              placeholder={t("knowledge.tagsPh")}
            />
          </div>
        </Space>
      </Modal>
    </div>
  );
}
