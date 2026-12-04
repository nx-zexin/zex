// 图元演示：渐变、圆、弧、文字、路径。
import { View, div } from "gpui-kit";
import { v_flex } from "gpui-base";
import { Canvas } from "zex.canvas";
import { asset } from "zex.canvas-demo";

export default class CanvasDemo extends View {
  render(cx) {
    if (!this.ticking) {
      this.ticking = true;
      this.t = 0;
      cx.timer.every(33, (tickCx) => {
        this.t += 0.05;
        tickCx.notify();
      });
    }

    const t = this.t;
    const ops = [
      // 扩展目录里的图片：asset() 把相对路径换成绝对路径
      { t: "image", src: asset("logo.png"), x: 6, y: 66, w: 34, h: 34 },
      // 线性渐变矩形
      {
        t: "rect",
        x: 8,
        y: 8,
        w: 164,
        h: 54,
        r: 12,
        fill: { type: "linear", from: "#8E7CFF", to: "#4ECDC4", angle: 20 },
      },
      // 文字
      { t: "text", x: 20, y: 26, s: "Canvas", size: 15, color: "#FFFFFF" },
      // 实心圆
      { t: "circle", cx: 40, cy: 105, r: 22, fill: "#FFB86C" },
      // 描边圆
      { t: "circle", cx: 100, cy: 105, r: 20, stroke: "#8E7CFF", sw: 3 },
      // 弧线（进度环效果），角度随时间转
      {
        t: "arc",
        cx: 150,
        cy: 105,
        r: 20,
        from: -90,
        to: -90 + 300 * (0.5 + 0.5 * Math.sin(t)),
        stroke: "#4ECDC4",
        sw: 4,
      },
    ];
    return v_flex()
      .size_full()
      .p(8)
      .child(Canvas().width(180).height(130).ops(JSON.stringify(ops)));
  }
}
