// 最近会话：彩色圆点 + 标题 + 相对时间。
import { View, div, Background } from "gpui-kit";
import { v_flex, h_flex } from "gpui-base";
import { hostSessions } from "zex.sessions-card";

function fmtAgo(ts) {
  if (!ts) return "";
  // 宿主给的是 unix 秒；兼容毫秒（大于 1e12 视为已是毫秒）
  const ms = ts < 1e12 ? ts * 1000 : ts;
  const mins = Math.floor((Date.now() - ms) / 60000);
  if (mins < 1) return "刚刚";
  if (mins < 60) return mins + " 分钟前";
  const hours = Math.floor(mins / 60);
  if (hours < 24) return hours + " 小时前";
  return Math.floor(hours / 24) + " 天前";
}

export default class SessionsCard extends View {
  render(cx) {
    const c = cx.theme().colors;
    const sessions = hostSessions() || [];
    const dots = ["#8E7CFF", "#4ECDC4", "#FFB86C"];

    let view = v_flex()
      .size_full()
      .p(16)
      .gap(10)
      .bg(Background.linear_gradient(180, "#FFFFFF16", "#FFFFFF00"))
      .child(
        h_flex()
          .items_center()
          .gap(6)
          .child(div().w(5).h(5).rounded_full().bg("#FFB86C"))
          .child(div().text_xs().text_color(c.muted_foreground).child("最近会话")),
      );

    if (!sessions.length) {
      view = view.child(div().text_xs().text_color(c.muted_foreground).child("暂无"));
      return view;
    }
    sessions.slice(0, 3).forEach((s, i) => {
      view = view.child(
        h_flex()
          .items_center()
          .gap(8)
          .child(div().w(6).h(6).rounded_full().bg(dots[i % dots.length]))
          .child(
            div()
              .text_xs()
              .text_color(c.foreground)
              .child(String(s.title || "").slice(0, 10)),
          )
          .child(div().flex_1())
          .child(div().text_xs().text_color(c.muted_foreground).child(fmtAgo(s.updatedAt))),
      );
    });
    return view;
  }
}
