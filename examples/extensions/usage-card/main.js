// 今日用量：消息条数 + token。
import { View, div } from "gpui-kit";
import { v_flex } from "gpui-base";
import { hostUsage } from "zex.usage-card";

function fmtTokens(n) {
  if (n >= 1000000) return (n / 1000000).toFixed(1) + "M";
  if (n >= 1000) return Math.round(n / 1000) + "k";
  return String(n);
}

export default class UsageCard extends View {
  render(cx) {
    const c = cx.theme().colors;
    const usage = hostUsage() || { messages: 0, tokens: 0 };

    return v_flex()
      .size_full()
      .gap(6)
      .p(14)
      .bg(c.background)
      .child(div().text_xs().text_color(c.muted_foreground).child("今日用量"))
      .child(div().text_lg().text_color(c.foreground).child(usage.messages + " 条"))
      .child(
        div()
          .text_xs()
          .text_color(c.muted_foreground)
          .child(fmtTokens(usage.tokens) + " tokens"),
      );
  }
}
