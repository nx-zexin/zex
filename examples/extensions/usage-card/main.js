// 今日用量：accent 色大数字。
import { View, div, Background } from "gpui-kit";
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
      .bg(Background.linear_gradient(180, "#FFFFFF16", "#FFFFFF00"))
      .child(
        h_flex()
          .items_center()
          .gap(6)
          .child(div().w(5).h(5).rounded_full().bg("#4ECDC4"))
          .child(div().text_xs().text_color(c.muted_foreground).child("今日用量")),
      )
      .child(
        h_flex()
          .items_center()
          .gap(6)
          .child(div().text_3xl().font_semibold().text_color("#4ECDC4").child(String(usage.messages)))
          .child(div().text_xs().text_color(c.muted_foreground).child("条")),
      )
      .child(
        h_flex()
          .items_center()
          .gap(6)
          .child(div().text_sm().text_color(c.foreground).child(fmtTokens(usage.tokens)))
          .child(div().text_xs().text_color(c.muted_foreground).child("tokens")),
      );
  }
}
