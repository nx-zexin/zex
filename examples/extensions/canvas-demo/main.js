// Canvas 动画演示：一个小球沿正弦轨迹跑 + 一个随相位伸缩的方块。
import { View, div } from "gpui-kit";
import { v_flex } from "gpui-base";
import { Canvas } from "zex.canvas";

export default class CanvasDemo extends View {
  render(cx) {
    // 只在第一次 render 启动定时器：render 会被反复调用，
    // 每次都起一个的话帧率会越滚越高
    if (!this.ticking) {
      this.ticking = true;
      this.t = 0;
      cx.timer.every(33, (tickCx) => {
        this.t += 0.08;
        tickCx.notify();
      });
    }

    const t = this.t;
    const cx0 = 90 + 60 * Math.sin(t);
    const cy0 = 70 + 28 * Math.cos(t * 1.3);
    const size = 20 + 12 * (0.5 + 0.5 * Math.sin(t * 2));

    const ops = [
      { t: "rect", x: 8, y: 8, w: 164, h: 124, r: 12, stroke: "#2A2A33", sw: 1 },
      // 轨迹参考线
      { t: "path", d: "M20 70 Q90 10 160 70 T160 110", stroke: "#2E3A4A", sw: 1 },
      // 移动的球
      { t: "path", d: circlePath(cx0, cy0, 12), fill: "#4ECDC4" },
      // 伸缩方块
      {
        t: "rect",
        x: 160 - size,
        y: 100 - size,
        w: size * 2,
        h: size * 2,
        r: 6,
        fill: "#8E7CFF",
      },
      // 一根随相位摆动的指针
      {
        t: "line",
        x1: 20,
        y1: 20,
        x2: 20 + 40 * Math.cos(t * 2),
        y2: 20 + 40 * Math.sin(t * 2),
        stroke: "#FFB86C",
        sw: 2,
      },
    ];
    return v_flex()
      .size_full()
      .p(8)
      .child(Canvas().width(180).height(140).ops(JSON.stringify(ops)));
  }
}

/** 用四段贝塞尔近似一个圆（Canvas 还没有原生 circle 指令）。 */
function circlePath(cx, cy, r) {
  const k = 0.5523 * r;
  return [
    `M${cx + r} ${cy}`,
    `C${cx + r} ${cy + k} ${cx + k} ${cy + r} ${cx} ${cy + r}`,
    `C${cx - k} ${cy + r} ${cx - r} ${cy + k} ${cx - r} ${cy}`,
    `C${cx - r} ${cy - k} ${cx - k} ${cy - r} ${cx} ${cy - r}`,
    `C${cx + k} ${cy - r} ${cx + r} ${cy - k} ${cx + r} ${cy}`,
    "Z",
  ].join(" ");
}
