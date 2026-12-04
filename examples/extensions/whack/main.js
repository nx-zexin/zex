// 打地鼠：3×3 格子，地鼠随机冒头，点中得分，30 秒一局。
//
// 为什么拆成 9 个小 Canvas：`ClickEvent` 不带坐标，宿主也拿不到
// 指针位置，所以"点了哪一格"必须由元素边界来区分 —— 每格一个
// 可点击的 div，里面再放自己的画布。
import { View, div } from "gpui-kit";
import { v_flex, h_flex } from "gpui-base";
import { Canvas } from "zex.canvas";

const COLS = 3;
const ROWS = 3;
const CELL_W = 72;
const CELL_H = 44;
const ROUND_SECONDS = 30;

export default class Whack extends View {
  render(cx) {
    if (!this.started) {
      this.started = true;
      this.holes = new Array(COLS * ROWS).fill(false);
      this.score = 0;
      this.missed = 0;
      this.timeLeft = ROUND_SECONDS;
      this.over = false;
      this.pop();

      // 地鼠每 850ms 换一个洞
      cx.timer.every(850, (tickCx) => {
        if (!this.over) {
          this.pop();
          tickCx.notify();
        }
      });
      // 倒计时
      cx.timer.every(1000, (tickCx) => {
        if (this.over) return;
        this.timeLeft -= 1;
        if (this.timeLeft <= 0) {
          this.timeLeft = 0;
          this.over = true;
          this.holes.fill(false);
        }
        tickCx.notify();
      });
    }

    const c = cx.theme().colors;
    const head = h_flex()
      .gap(12)
      .items_center()
      .child(
        div()
          .text_xs()
          .text_color(c.muted_foreground)
          .child(this.over ? `结束 · 得分 ${this.score}` : `得分 ${this.score}`),
      )
      .child(
        div()
          .text_xs()
          .text_color(this.timeLeft <= 5 && !this.over ? "#FF6B6B" : c.muted_foreground)
          .child(this.over ? "点重新开始" : `剩余 ${this.timeLeft}s`),
      );

    const rows = [];
    for (let row = 0; row < ROWS; row++) {
      const cells = [];
      for (let col = 0; col < COLS; col++) {
        cells.push(this.cell(row * COLS + col, c));
      }
      rows.push(h_flex().gap(6).children(cells));
    }

    return v_flex()
      .size_full()
      .p(12)
      .gap(8)
      .child(head)
      .child(v_flex().gap(6).children(rows));
  }

  /** 一局结束点任意格子重开。 */
  reset() {
    this.holes = new Array(COLS * ROWS).fill(false);
    this.score = 0;
    this.timeLeft = ROUND_SECONDS;
    this.over = false;
    this.pop();
  }

  pop() {
    this.holes.fill(false);
    this.holes[Math.floor(Math.random() * this.holes.length)] = true;
  }

  cell(index, c) {
    const up = this.holes[index];
    const fill = up ? "#FFB86C" : "#23232B";
    const radius = 8;
    const ops = up
      ? [
          { t: "rect", x: 0, y: 0, w: CELL_W, h: CELL_H, r: radius, fill: "#2A2A33" },
          { t: "circle", cx: CELL_W / 2, cy: CELL_H / 2, r: 15, fill },
          { t: "circle", cx: CELL_W / 2 - 5, cy: CELL_H / 2 - 3, r: 2, fill: "#23232B" },
          { t: "circle", cx: CELL_W / 2 + 5, cy: CELL_H / 2 - 3, r: 2, fill: "#23232B" },
        ]
      : [{ t: "rect", x: 0, y: 0, w: CELL_W, h: CELL_H, r: radius, fill }];

    return div()
      .w(CELL_W)
      .h(CELL_H)
      .on_click((_event, clickCx) => {
        if (this.over) {
          this.reset();
          clickCx.notify();
          return;
        }
        if (this.holes[index]) {
          this.score += 1;
          this.holes[index] = false;
          clickCx.notify();
        }
      })
      .child(Canvas().width(CELL_W).height(CELL_H).ops(JSON.stringify(ops)));
  }
}
