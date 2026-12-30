import type { Locator } from "playwright-core";

/** rc-motion 的 prepare 阶段也可能是 transform:none 且动画列表为空。
 * 等到本次弹窗脱离整个 zoom 队列，再让 Playwright 检查按钮是否真正可点击。 */
export function settledModal(dialog: Locator): Locator {
  return dialog.and(dialog.page().locator('.ant-modal:not(.ant-zoom):not([class*="ant-zoom-"])'));
}

export function confirmButton(dialog: Locator): Locator {
  return settledModal(dialog).getByRole("button", { name: /确.*定|OK/ });
}
