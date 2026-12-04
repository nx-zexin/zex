// 今日用量：消息条数为主，token 用强调色。
import { View, div } from "gpui-kit";
import { v_flex, h_flex } from "gpui-base";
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
      .p(16)
      .gap(10)
      .justify_between()
      .child(div().text_xs().text_color(c.muted_foreground).child("今日用量"))
      .child(
        h_flex()
          .items_center()
          .gap(6)
          .child(div().text_3xl().font_semibold().text_color(c.foreground).child(String(usage.messages)))
          .child(div().text_xs().text_color(c.muted_foreground).child("条")),
      )
      .child(
        h_flex()
          .items_center()
          .gap(6)
          .child(div().text_sm().text_color(c.primary).child(fmtTokens(usage.tokens)))
          .child(div().text_xs().text_color(c.muted_foreground).child("tokens")),
      );
  }
}
