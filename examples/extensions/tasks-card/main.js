// 任务统计：彩色标签点 + 大数字 + 完成率进度条。
import { View, div, Background } from "gpui-kit";
import { v_flex, h_flex } from "gpui-base";
import { hostTasks } from "zex.tasks-card";

export default class TasksCard extends View {
  render(cx) {
    const c = cx.theme().colors;
    const tasks = hostTasks() || [];
    const total = tasks.length;
    const done = tasks.filter((t) => t.status === "Completed").length;
    const failed = tasks.filter((t) => t.status === "Failed").length;
    const running = tasks.filter((t) => t.status === "Running").length;
    const pct = total ? Math.round((done / total) * 100) : 0;

    return v_flex()
      .size_full()
      .p(16)
      .gap(10)
      .justify_between()
      // 顶部一层极淡白光，卡片不再是纯色块
      .bg(Background.linear_gradient(180, "#FFFFFF16", "#FFFFFF00"))
      .child(
        h_flex()
          .items_center()
          .gap(6)
          .child(div().w(5).h(5).rounded_full().bg("#8E7CFF"))
          .child(div().text_xs().text_color(c.muted_foreground).child("任务")),
      )
      .child(
        h_flex()
          .items_center()
          .gap(6)
          .child(div().text_3xl().font_semibold().text_color("#8E7CFF").child(String(total)))
          .child(div().text_xs().text_color(c.muted_foreground).child("项")),
      )
      .child(
        v_flex()
          .gap(8)
          .child(
            div()
              .h(4)
              .w_full()
              .rounded_full()
              .bg(c.muted)
              .child(
                div()
                  .h_full()
                  .rounded_full()
                  .bg(Background.linear_gradient(90, "#8E7CFF", "#4ECDC4"))
                  .w(pct + "%"),
              ),
          )
          .child(
            div()
              .text_xs()
              .text_color(c.muted_foreground)
              .child(`完成 ${done} · 失败 ${failed}${running ? " · 运行 " + running : ""}`),
          ),
      );
  }
}
