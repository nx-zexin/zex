// 最近会话：最多三条。
import { View, div } from "gpui-kit";
import { v_flex } from "gpui-base";
import { hostSessions } from "zex.sessions-card";

export default class SessionsCard extends View {
  render(cx) {
    const c = cx.theme().colors;
    const sessions = hostSessions() || [];

    let view = v_flex()
      .size_full()
      .gap(4)
      .p(14)
      .bg(c.background)
      .child(div().text_xs().text_color(c.muted_foreground).child("最近会话"));

    if (!sessions.length) {
      view = view.child(div().text_xs().text_color(c.muted_foreground).child("暂无"));
    }
    sessions.slice(0, 3).forEach((s) => {
      view = view.child(
        div()
          .text_xs()
          .text_color(c.muted_foreground)
          .child("· " + String(s.title || "").slice(0, 14)),
      );
    });
    return view;
  }
}
