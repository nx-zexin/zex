//! 脚本可用的 2D 绘制组件。
//!
//! 脚本拿不到窗口和 GPU 句柄：它把绘制指令算成一段 JSON 交给
//! `Canvas().ops(...)`，由这里翻译成 gpui 的矢量绘制调用。好处是脚本侧
//! 只依赖纯数据 —— 参数写错了最坏是这一帧画不出来，不会把宿主带崩。
//!
//! 指令格式（每条一个对象，按数组顺序画）：
//!
//! ```json
//! [
//!   {"t":"clear","fill":"#101014"},
//!   {"t":"rect","x":8,"y":8,"w":80,"h":40,"r":6,"fill":"#8E7CFF","stroke":"#fff","sw":1},
//!   {"t":"line","x1":0,"y1":0,"x2":100,"y2":100,"stroke":"#4ECDC4","sw":2},
//!   {"t":"path","d":"M0 0 L40 0 Q60 20 40 40 Z","fill":"#FFB86C","stroke":"#fff","sw":1.5}
//! ]
//! ```
//!
//! 坐标是相对 canvas 左上角的逻辑像素。

use gpui_shell::anyhow::Result;
use std::cell::RefCell;
use std::collections::HashMap;
use std::sync::Arc;

use gpui_shell::gpui::{
    AnyElement, Background, BorderStyle, Bounds, Corners, Edges, Hsla, PaintQuad, ParentElement,
    PathBuilder, Pixels, Point, RenderImage, Styled, Window, canvas, div, linear_color_stop,
    linear_gradient, point, px, rgb, rgba, size,
};
use gpui_shell::{
    ArgumentDescriptor, ArgumentSchema, COMPONENT_REGISTRY_API_VERSION, ComponentArgument,
    ComponentDescriptor, ComponentMaterializer, ComponentPayload, ComponentRegistry,
    ConstructorDescriptor, FrozenComponentRegistry, MaterializeRequest, MethodDescriptor,
    RegistryError,
};
use image::Frame;
use serde_json::Value;
use smallvec::SmallVec;

/// 脚本 import 这个模块拿到组件。
pub const MODULE: &str = "zex.canvas";

/// 一个数值方法参数（宽/高）。
#[derive(Debug)]
struct Num(f32);
/// 绘制指令 JSON。
#[derive(Debug)]
struct Ops(String);

/// 组装给宿主用的冻结注册表。
pub fn registry() -> Result<FrozenComponentRegistry, RegistryError> {
    let mut registry = ComponentRegistry::new(COMPONENT_REGISTRY_API_VERSION, MODULE)?;
    registry.register(
        ComponentDescriptor::new("Canvas", Arc::new(CanvasMaterializer))
            .with_documentation(
                "一块可以自由绘制的画布。用 `Canvas()` 建，`.ops(json)` 交给它指令。",
            )
            .with_constructors(vec![ConstructorDescriptor::new(
                "Canvas",
                Vec::new(),
                |_| Ok(ComponentPayload::new(())),
            )])
            .with_methods(vec![
                number_method("width"),
                number_method("height"),
                MethodDescriptor::new(
                    "ops",
                    vec![ArgumentDescriptor::new("ops", ArgumentSchema::String)],
                    |arguments| match arguments {
                        [ComponentArgument::String(value)] => {
                            Ok(ComponentPayload::new(Ops(value.clone())))
                        }
                        _ => Err("Canvas.ops 需要一个 JSON 字符串".to_string()),
                    },
                )
                .with_documentation("绘制指令数组的 JSON 字符串，按顺序执行。"),
            ]),
    )?;
    registry.freeze()
}

/// 宽/高是同一套逻辑，用下标区分，省一份重复。
fn number_method(name: &'static str) -> MethodDescriptor {
    let doc: &'static str = match name {
        "width" => "画布宽度（逻辑像素）。",
        _ => "画布高度（逻辑像素）。",
    };
    MethodDescriptor::new(
        name,
        vec![ArgumentDescriptor::new(name, ArgumentSchema::Number)],
        move |arguments| match arguments {
            [ComponentArgument::Number(value)] => Ok(ComponentPayload::new(Num(*value as f32))),
            _ => Err(format!("Canvas.{name} 需要一个数字")),
        },
    )
    .with_documentation(doc)
}

thread_local! {
    /// 解码过的图片。按路径缓存：每帧重新解码一张卡片会非常卡。
    static IMAGE_CACHE: RefCell<HashMap<String, Arc<RenderImage>>> = RefCell::new(HashMap::new());
}

/// 读文件并解码成 gpui 能画的图。
///
/// 失败返回 `None` 而不是报错：卡片里一张图读不出来，其余照画不误。
fn load_image(path: &str) -> Option<Arc<RenderImage>> {
    if let Some(cached) = IMAGE_CACHE.with(|c| c.borrow().get(path).cloned()) {
        return Some(cached);
    }
    let bytes = std::fs::read(path).ok()?;
    let decoded = image::load_from_memory(&bytes).ok()?;
    // gpui 的 `RenderImage` 按 **BGRA** 解释像素，`to_rgba8()` 给的是 RGBA。
    // 不换序的话红蓝互换，青色的图会画成黄绿色。
    let rgba = decoded.to_rgba8();
    let (width, height) = rgba.dimensions();
    let mut bgra = Vec::with_capacity(rgba.len());
    for pixel in rgba.pixels() {
        bgra.extend_from_slice(&[pixel[2], pixel[1], pixel[0], pixel[3]]);
    }
    let buffer = image::ImageBuffer::from_raw(width, height, bgra)?;
    let frame = Frame::new(buffer);
    let image = Arc::new(RenderImage::new(SmallVec::from_elem(frame, 1)));
    IMAGE_CACHE.with(|c| c.borrow_mut().insert(path.to_string(), image.clone()));
    Some(image)
}

struct CanvasMaterializer;

impl ComponentMaterializer for CanvasMaterializer {
    fn materialize(&self, request: MaterializeRequest<'_>) -> Result<AnyElement> {
        let mut width: Option<f32> = None;
        let mut height: Option<f32> = None;
        let mut raw = String::new();
        for method in request.methods() {
            match method.name() {
                "width" => width = method.payload().downcast_ref::<Num>().map(|n| n.0),
                "height" => height = method.payload().downcast_ref::<Num>().map(|n| n.0),
                "ops" => {
                    if let Some(ops) = method.payload().downcast_ref::<Ops>() {
                        raw = ops.0.clone();
                    }
                }
                _ => {}
            }
        }

        // 解析失败就画成空画布：一张图没了，不该连累整个界面
        let ops: Vec<Value> = serde_json::from_str(&raw).unwrap_or_default();
        // prepaint 阶段（还有 `App`）把图解码好：paint 阶段拿不到 App
        let image_sources: Vec<(usize, String)> = ops
            .iter()
            .enumerate()
            .filter(|(_, op)| op.get("t").and_then(Value::as_str) == Some("image"))
            .filter_map(|(index, op)| {
                op.get("src")
                    .and_then(Value::as_str)
                    .map(|src| (index, src.to_string()))
            })
            .collect();

        let painted = ops.clone();
        let element = canvas(
            move |_, _, _| {
                let mut loaded: HashMap<usize, Arc<RenderImage>> = HashMap::new();
                for (index, src) in &image_sources {
                    if let Some(image) = load_image(src) {
                        loaded.insert(*index, image);
                    }
                }
                loaded
            },
            move |bounds, loaded, window, _| paint(&painted, &loaded, bounds, window),
        )
        // 绝对定位填满外层容器：文字要叠在它上面，所以它必须是一个
        // 独立铺满的层，而不是把容器撑开
        .absolute()
        .size_full();

        // 文字走叠加的文本元素：canvas 的 paint 阶段拿不到字体系统，
        // 在那里做 shaping 要么借不到窗口，要么每帧重排。垫在上层够用。
        let mut wrapper = div().relative();
        if let Some(w) = width {
            wrapper = wrapper.w(px(w));
        }
        if let Some(h) = height {
            wrapper = wrapper.h(px(h));
        }
        // 画布垫底，文字叠加其上：反过来文字会被矩形盖住
        wrapper = wrapper.child(element);
        for op in &ops {
            if op.get("t").and_then(Value::as_str) != Some("text") {
                continue;
            }
            let Some(text) = op.get("s").and_then(Value::as_str) else {
                continue;
            };
            let size = num(op, "size").max(1.0);
            // 对齐靠估算宽度挪左边界：canvas 的文字是叠加层，没有排版宽度可用
            let estimate = text.chars().count() as f32 * size * 0.55;
            let shift = match op.get("align").and_then(Value::as_str) {
                Some("center") => estimate / 2.0,
                Some("right") => estimate,
                _ => 0.0,
            };
            wrapper = wrapper.child(
                div()
                    .absolute()
                    .left(px(num(op, "x") - shift))
                    .top(px(num(op, "y")))
                    .text_size(px(size))
                    .text_color(
                        op.get("color")
                            .and_then(Value::as_str)
                            .and_then(parse_hex)
                            .unwrap_or_default(),
                    )
                    .child(text.to_string()),
            );
        }
        request.finish(wrapper)
    }
}

/// 把一条指令画到窗口上。
fn paint(
    ops: &[Value],
    images: &HashMap<usize, Arc<RenderImage>>,
    bounds: Bounds<Pixels>,
    window: &mut Window,
) {
    for (index, op) in ops.iter().enumerate() {
        match op.get("t").and_then(Value::as_str).unwrap_or_default() {
            "clear" => {
                if let Some(fill) = background_of(op) {
                    window.paint_quad(quad(bounds, 0.0, fill, None, 0.0));
                }
            }
            "rect" if num(op, "rotate") != 0.0 => {
                // 旋转过的矩形不是轴对齐的，画不成 quad，改成四条边的路径
                let (x, y, w, h) = (num(op, "x"), num(op, "y"), num(op, "w"), num(op, "h"));
                let corners = [(x, y), (x + w, y), (x + w, y + h), (x, y + h)];
                let mut builder = if fill_color_of(op).is_some() {
                    PathBuilder::fill()
                } else {
                    PathBuilder::stroke(px(num(op, "sw").max(1.0)))
                };
                for (index, (cx0, cy0)) in corners.iter().enumerate() {
                    let target = spun_at(bounds, op, *cx0, *cy0);
                    if index == 0 {
                        builder.move_to(target);
                    } else {
                        builder.line_to(target);
                    }
                }
                builder.close();
                if let Ok(path) = builder.build() {
                    if let Some(color) = stroke_of(op).or_else(|| fill_color_of(op)) {
                        window.paint_path(path, color);
                    }
                }
            }
            "rect" => {
                let area = Bounds::new(
                    at(bounds, num(op, "x"), num(op, "y")),
                    size(px(num(op, "w")), px(num(op, "h"))),
                );
                let stroke = stroke_of(op);
                let width = num(op, "sw");
                if background_of(op).is_some() || stroke.is_some() {
                    window.paint_quad(quad(
                        area,
                        num(op, "r"),
                        background_of(op).unwrap_or_default(),
                        stroke,
                        width,
                    ));
                }
            }
            "line" => {
                let mut builder = PathBuilder::stroke(px(num(op, "sw").max(1.0)));
                builder.move_to(spun_at(bounds, op, num(op, "x1"), num(op, "y1")));
                builder.line_to(spun_at(bounds, op, num(op, "x2"), num(op, "y2")));
                if let Ok(path) = builder.build() {
                    if let Some(color) = stroke_of(op) {
                        window.paint_path(path, color);
                    }
                }
            }
            "image" => {
                let Some(data) = images.get(&index).cloned() else {
                    continue;
                };
                let area = Bounds::new(
                    at(bounds, num(op, "x"), num(op, "y")),
                    size(px(num(op, "w")), px(num(op, "h"))),
                );
                // 画不出图片不该打断整帧：其余的图照样画
                // `clip` 缩小图片的可见区域（相对目标矩形），用来做局部取景
                let visible = op
                    .get("clip")
                    .map(|clip| {
                        Bounds::new(
                            point(
                                area.origin.x + px(num(clip, "x")),
                                area.origin.y + px(num(clip, "y")),
                            ),
                            size(px(num(clip, "w")), px(num(clip, "h"))),
                        )
                    })
                    .unwrap_or(area);
                let _ = window.paint_image(
                    area,
                    visible,
                    Corners::all(px(num(op, "r"))),
                    data,
                    0,
                    false,
                );
            }
            "circle" => {
                let (mut cx0, mut cy0) = (num(op, "cx"), num(op, "cy"));
                (cx0, cy0) = spin(op, cx0, cy0);
                let radius = num(op, "r");
                if radius <= 0.0 {
                    continue;
                }
                // 圆用四段三次贝塞尔近似，误差在 0.02% 以内
                let k = 0.5523 * radius;
                let mut builder = if fill_color_of(op).is_some() {
                    PathBuilder::fill()
                } else {
                    PathBuilder::stroke(px(num(op, "sw").max(1.0)))
                };
                builder.move_to(at(bounds, cx0 + radius, cy0));
                builder.cubic_bezier_to(
                    at(bounds, cx0, cy0 + radius),
                    at(bounds, cx0 + radius, cy0 + k),
                    at(bounds, cx0 + k, cy0 + radius),
                );
                builder.cubic_bezier_to(
                    at(bounds, cx0 - radius, cy0),
                    at(bounds, cx0 - k, cy0 + radius),
                    at(bounds, cx0 - radius, cy0 + k),
                );
                builder.cubic_bezier_to(
                    at(bounds, cx0, cy0 - radius),
                    at(bounds, cx0 - radius, cy0 - k),
                    at(bounds, cx0 - k, cy0 - radius),
                );
                builder.cubic_bezier_to(
                    at(bounds, cx0 + radius, cy0),
                    at(bounds, cx0 + k, cy0 - radius),
                    at(bounds, cx0 + radius, cy0 - k),
                );
                builder.close();
                if let Ok(path) = builder.build() {
                    if let Some(color) = stroke_of(op) {
                        window.paint_path(path, color);
                    } else if let Some(filled) = fill_color_of(op) {
                        window.paint_path(path, filled);
                    }
                }
            }
            "arc" => {
                // 角度用度，0 度指向右，顺时针为正；用折线近似，段数固定
                let (mut cx0, mut cy0) = (num(op, "cx"), num(op, "cy"));
                (cx0, cy0) = spin(op, cx0, cy0);
                let radius = num(op, "r");
                let (from, to) = (num(op, "from"), num(op, "to"));
                let Some(color) = stroke_of(op) else { continue };
                let steps = 48;
                let mut builder = PathBuilder::stroke(px(num(op, "sw").max(1.0)));
                for step in 0..=steps {
                    let ratio = step as f32 / steps as f32;
                    let angle = (from + (to - from) * ratio).to_radians();
                    let point = at(
                        bounds,
                        cx0 + radius * angle.cos(),
                        cy0 + radius * angle.sin(),
                    );
                    if step == 0 {
                        builder.move_to(point);
                    } else {
                        builder.line_to(point);
                    }
                }
                if let Ok(path) = builder.build() {
                    window.paint_path(path, color);
                }
            }
            "path" => {
                let Some(d) = op.get("d").and_then(Value::as_str) else {
                    continue;
                };
                let filled = fill_color_of(op);
                let stroke = stroke_of(op);
                let mut builder = if filled.is_some() {
                    PathBuilder::fill()
                } else {
                    PathBuilder::stroke(px(num(op, "sw").max(1.0)))
                };
                trace_path(&mut builder, d, bounds, op);
                if let Ok(path) = builder.build() {
                    if let Some(filled) = stroke.or(filled) {
                        window.paint_path(path, filled);
                    }
                }
            }
            _ => {}
        }
    }
}

/// 一个圆角矩形块。
fn quad(
    bounds: Bounds<Pixels>,
    radius: f32,
    fill: Background,
    stroke: Option<Hsla>,
    stroke_width: f32,
) -> PaintQuad {
    PaintQuad {
        bounds,
        corner_radii: Corners::all(px(radius)),
        background: fill,
        border_widths: Edges::all(px(stroke_width)),
        border_color: stroke.unwrap_or_default(),
        border_style: BorderStyle::default(),
    }
}

/// 画布内的相对坐标 → 窗口坐标。
fn at(bounds: Bounds<Pixels>, x: f32, y: f32) -> Point<Pixels> {
    point(bounds.origin.x + px(x), bounds.origin.y + px(y))
}

/// 按图元自己的 `rotate`（度，绕 `ox`/`oy`）变换一个点。
///
/// 直接在坐标上做，而不是用 PathBuilder 的矩阵：一个图元一个角度，
/// 矩阵还要考虑叠加顺序，算起来反而更绕。
fn spin(op: &Value, x: f32, y: f32) -> (f32, f32) {
    let degrees = num(op, "rotate");
    if degrees == 0.0 {
        return (x, y);
    }
    let (ox, oy) = (num(op, "ox"), num(op, "oy"));
    let (sin, cos) = degrees.to_radians().sin_cos();
    let (dx, dy) = (x - ox, y - oy);
    (ox + dx * cos - dy * sin, oy + dx * sin + dy * cos)
}

/// 变换后落到窗口坐标。
fn spun_at(bounds: Bounds<Pixels>, op: &Value, x: f32, y: f32) -> Point<Pixels> {
    let (x, y) = spin(op, x, y);
    at(bounds, x, y)
}

fn num(op: &Value, key: &str) -> f32 {
    op.get(key).and_then(Value::as_f64).unwrap_or(0.0) as f32
}

/// 只取纯色填充（path 的填充不吃渐变，这里返回主色）。
fn fill_color_of(op: &Value) -> Option<Hsla> {
    op.get("fill").and_then(Value::as_str).and_then(parse_hex)
}

/// `fill` 要么是一个颜色，要么是一个线性渐变对象。
fn background_of(op: &Value) -> Option<Background> {
    match op.get("fill") {
        Some(Value::String(text)) => parse_hex(text).map(Background::from),
        Some(Value::Object(spec)) => {
            // 两种写法：`from`/`to` 两色，或 `stops: [[color, pos], ...]`。
            // gpui 的线性渐变只有两个色标，多出的中间色取首尾代替。
            let (from, to) = match (spec.get("from"), spec.get("to"), spec.get("stops")) {
                (Some(from), Some(to), _) => (
                    from.as_str().and_then(parse_hex)?,
                    to.as_str().and_then(parse_hex)?,
                ),
                (_, _, Some(stops)) => {
                    let list = stops.as_array()?;
                    let first = list
                        .first()?
                        .as_array()?
                        .first()?
                        .as_str()
                        .and_then(parse_hex)?;
                    let last = list
                        .last()?
                        .as_array()?
                        .first()?
                        .as_str()
                        .and_then(parse_hex)?;
                    (first, last)
                }
                _ => return None,
            };
            let angle = spec.get("angle").and_then(Value::as_f64).unwrap_or(90.0) as f32;
            Some(linear_gradient(
                angle,
                linear_color_stop(from, 0.0),
                linear_color_stop(to, 1.0),
            ))
        }
        _ => None,
    }
}

fn stroke_of(op: &Value) -> Option<Hsla> {
    op.get("stroke").and_then(Value::as_str).and_then(parse_hex)
}

/// `#RRGGBB` 或 `#RRGGBBAA`（前缀 `#` 可省）。
fn parse_hex(text: &str) -> Option<Hsla> {
    let hex = text.trim().trim_start_matches('#');
    let value = u32::from_str_radix(hex, 16).ok()?;
    match hex.len() {
        6 => Some(rgb(value).into()),
        8 => Some(rgba(value).into()),
        _ => None,
    }
}

/// 简化版 SVG 路径：支持 M / L / Q / C / Z，绝对坐标。
///
/// 不做相对命令和弧线：卡片里的图形用不到，写了也测不过来。
fn trace_path(builder: &mut PathBuilder, d: &str, bounds: Bounds<Pixels>, op: &Value) {
    let mut command = ' ';
    let mut values: Vec<f32> = Vec::new();
    let mut chars = d.chars().peekable();

    let flush = |command: char, values: &mut Vec<f32>, builder: &mut PathBuilder| {
        let mut it = values.drain(..);
        match command {
            'M' => {
                if let (Some(x), Some(y)) = (it.next(), it.next()) {
                    builder.move_to(spun_at(bounds, op, x, y));
                }
            }
            'L' => {
                if let (Some(x), Some(y)) = (it.next(), it.next()) {
                    builder.line_to(spun_at(bounds, op, x, y));
                }
            }
            'Q' => {
                if let (Some(cx), Some(cy), Some(x), Some(y)) =
                    (it.next(), it.next(), it.next(), it.next())
                {
                    builder.curve_to(spun_at(bounds, op, x, y), spun_at(bounds, op, cx, cy));
                }
            }
            'C' => {
                if let (Some(c1x), Some(c1y), Some(c2x), Some(c2y), Some(x), Some(y)) = (
                    it.next(),
                    it.next(),
                    it.next(),
                    it.next(),
                    it.next(),
                    it.next(),
                ) {
                    builder.cubic_bezier_to(
                        spun_at(bounds, op, x, y),
                        spun_at(bounds, op, c1x, c1y),
                        spun_at(bounds, op, c2x, c2y),
                    );
                }
            }
            'Z' => builder.close(),
            _ => {}
        }
    };

    while let Some(ch) = chars.next() {
        if ch.is_ascii_alphabetic() {
            flush(command, &mut values, builder);
            command = ch.to_ascii_uppercase();
        } else if ch.is_ascii_digit() || ch == '-' || ch == '.' || ch == ' ' || ch == ',' {
            if ch == ' ' || ch == ',' {
                continue;
            }
            let mut text = String::from(ch);
            while let Some(next) = chars.peek() {
                if next.is_ascii_digit() || *next == '.' {
                    text.push(*next);
                    chars.next();
                } else {
                    break;
                }
            }
            if let Ok(v) = text.parse::<f32>() {
                values.push(v);
            }
        }
    }
    flush(command, &mut values, builder);
}
