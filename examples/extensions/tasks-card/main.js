// 任务统计：总数 + 完成/失败/运行。
import { View, div } from "gpui-kit";
import { v_flex } from "gpui-base";
import { hostTasks } from "zex.tasks-card";

export default class TasksCard extends View {
  render(cx) {
    const c = cx.theme().colors;
    const tasks = hostTasks() || [];
    const running = tasks.filter((t) => t.status === "Running").length;
    const done = tasks.filter((t) => t.status === "Completed").length;
    const failed = tasks.filter((t) => t.status === "Failed").length;

    return v_flex()
      .size_full()
      .gap(6)
      .p(14)
      .bg(c.background)
      .child(div().text_xs().text_color(c.muted_foreground).child("任务"))
      .child(div().text_lg().text_color(c.foreground).child(String(tasks.length)))
      .child(
        div()
          .text_xs()
          .text_color(c.muted_foreground)
          .child(`完成 ${done} · 失败 ${failed}${running ? " · 运行 " + running : ""}`),
      );
  }
}
