// 今日概览卡片：任务 / 用量 / 最近会话。
import { View, div } from "gpui-kit";
import { v_flex } from "gpui-base";
import { hostTasks, hostSessions, hostUsage } from "zex.overview";

function fmtTokens(n) {
  if (n >= 1000000) return (n / 1000000).toFixed(1) + "M";
  if (n >= 1000) return Math.round(n / 1000) + "k";
  return String(n);
}

export default class Overview extends View {
  render(cx) {
    const c = cx.theme().colors;
    try {
      return this.draw(c);
    } catch (e) {
      // 渲染异常不吞：卡片上直接显示，便于排查
      return v_flex().size_full().p(10).bg(c.background).child(
        div().text_xs().text_color(c.foreground).child("ERR: " + String(e)),
      );
    }
  }

  draw(c) {
    const tasks = hostTasks() || [];
    const sessions = hostSessions() || [];
    const usage = hostUsage() || { messages: 0, tokens: 0 };
    const running = tasks.filter((t) => t.status === "Running").length;
    const done = tasks.filter((t) => t.status === "Completed").length;
    const failed = tasks.filter((t) => t.status === "Failed").length;

    let view = v_flex()
      .size_full()
      .gap(6)
      .p(14)
      .bg(c.background)
      .child(div().text_sm().text_color(c.foreground).child("今日概览"))
      .child(
        div()
          .text_xs()
          .text_color(c.muted_foreground)
          .child(`任务 ${tasks.length} 项 · 完成 ${done} · 失败 ${failed}`),
      )
      .child(
        div()
          .text_xs()
          .text_color(c.muted_foreground)
          .child(`今日 ${usage.messages} 条消息 · ${fmtTokens(usage.tokens)} tokens`),
      );

    if (sessions.length) {
      view = view.child(div().text_xs().text_color(c.muted_foreground).child("最近会话"));
      sessions.slice(0, 2).forEach((s) => {
        view = view.child(
          div()
            .text_xs()
            .text_color(c.muted_foreground)
            .child("· " + String(s.title || "").slice(0, 20)),
        );
      });
    }
    return view;
  }
}
