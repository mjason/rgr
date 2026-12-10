//! Declarative UI tree model parsed from mruby Hashes for `ratatui` rendering.

use ratatui::layout::{Alignment, Constraint};
use ratatui::style::{Color, Modifier, Style};
use ratatui::widgets::{BorderType, Borders, Padding};
use rgr_mruby::{Context, Value};

#[derive(Debug, Clone, Copy, Default)]
pub enum BorderKind {
    #[default]
    None,
    Plain,
    Rounded,
}

impl BorderKind {
    pub const fn borders(self) -> Borders {
        match self {
            Self::None => Borders::NONE,
            Self::Plain | Self::Rounded => Borders::ALL,
        }
    }

    pub const fn border_type(self) -> BorderType {
        match self {
            Self::Rounded => BorderType::Rounded,
            Self::None | Self::Plain => BorderType::Plain,
        }
    }
}

#[derive(Debug, Clone)]
pub struct NodeProps {
    pub constraint: Constraint,
    pub border: BorderKind,
    pub title: Option<String>,
    pub border_style: Style,
    pub style: Style,
    pub padding: Padding,
}

impl Default for NodeProps {
    fn default() -> Self {
        Self {
            constraint: Constraint::Fill(1),
            border: BorderKind::None,
            title: None,
            border_style: Style::default(),
            style: Style::default(),
            padding: Padding::ZERO,
        }
    }
}

#[derive(Debug, Clone)]
pub struct StyledSpan {
    pub text: String,
    pub style: Style,
}

#[derive(Debug, Clone)]
pub struct StyledLine {
    pub spans: Vec<StyledSpan>,
}

/// Declarative node rendered onto a `ratatui::Frame`.
#[derive(Debug, Clone)]
pub enum UiNode {
    VStack {
        children: Vec<Self>,
        props: NodeProps,
    },
    HStack {
        children: Vec<Self>,
        props: NodeProps,
    },
    Overlay {
        base: Box<Self>,
        modal: Box<Self>,
        width_pct: u16,
        height_pct: u16,
        props: NodeProps,
    },
    Paragraph {
        lines: Vec<StyledLine>,
        wrap: bool,
        scroll: (u16, u16),
        alignment: Alignment,
        props: NodeProps,
    },
    List {
        items: Vec<StyledLine>,
        selected: Option<usize>,
        highlight_style: Style,
        highlight_symbol: Option<String>,
        props: NodeProps,
    },
    Input {
        text: String,
        placeholder: Option<String>,
        cursor_col: Option<u16>,
        cursor_row: Option<u16>,
        scroll: u16,
        show_cursor: bool,
        props: NodeProps,
    },
    Spacer {
        props: NodeProps,
    },
}

impl UiNode {
    #[must_use]
    pub const fn props(&self) -> &NodeProps {
        match self {
            Self::VStack { props, .. }
            | Self::HStack { props, .. }
            | Self::Overlay { props, .. }
            | Self::Paragraph { props, .. }
            | Self::List { props, .. }
            | Self::Input { props, .. }
            | Self::Spacer { props } => props,
        }
    }
}

/* ---------- Hash lookup helpers (accept Symbol or String keys) ---------- */

fn hash_get(ctx: Context, hash: Value, key: &core::ffi::CStr) -> Option<Value> {
    let v = ctx.hash_get(hash, ctx.symbol(key));
    if !v.is_nil() {
        return Some(v);
    }
    let s = key.to_str().ok()?;
    // Scope the temporary mruby String lookup key so repeated misses across
    // hundreds of UI nodes/spans never grow mruby's GC arena.
    let _arena = ctx.arena_guard();
    let v2 = ctx.hash_get(hash, ctx.str(s));
    if v2.is_nil() { None } else { Some(v2) }
}

fn value_as_name(ctx: Context, val: Value) -> Option<String> {
    if let Some(s) = val.to_string_lossy() {
        Some(s)
    } else {
        ctx.symbol_name(val)
    }
}

fn value_as_u16(val: Value) -> Option<u16> {
    val.as_i64().and_then(|n| u16::try_from(n).ok())
}

fn parse_color(name: &str) -> Option<Color> {
    if let Some(hex) = name.strip_prefix('#')
        && hex.len() == 6
    {
        let r = u8::from_str_radix(&hex[0..2], 16).ok()?;
        let g = u8::from_str_radix(&hex[2..4], 16).ok()?;
        let b = u8::from_str_radix(&hex[4..6], 16).ok()?;
        return Some(Color::Rgb(r, g, b));
    }

    match name.to_ascii_lowercase().as_str() {
        "reset" => Some(Color::Reset),
        "black" => Some(Color::Black),
        "red" => Some(Color::Red),
        "green" => Some(Color::Green),
        "yellow" => Some(Color::Yellow),
        "blue" => Some(Color::Blue),
        "magenta" => Some(Color::Magenta),
        "cyan" => Some(Color::Cyan),
        "gray" | "grey" => Some(Color::Gray),
        "dark_gray" | "dark_grey" => Some(Color::DarkGray),
        "light_red" => Some(Color::LightRed),
        "light_green" => Some(Color::LightGreen),
        "light_yellow" => Some(Color::LightYellow),
        "light_blue" => Some(Color::LightBlue),
        "light_magenta" => Some(Color::LightMagenta),
        "light_cyan" => Some(Color::LightCyan),
        "white" => Some(Color::White),
        _ => None,
    }
}

fn parse_style(ctx: Context, val: Option<Value>) -> Style {
    let Some(h) = val else {
        return Style::default();
    };
    if !h.is_hash() {
        return Style::default();
    }

    let mut style = Style::default();
    if let Some(fg) = hash_get(ctx, h, c"fg")
        .and_then(|v| value_as_name(ctx, v))
        .and_then(|s| parse_color(&s))
    {
        style = style.fg(fg);
    }
    if let Some(bg) = hash_get(ctx, h, c"bg")
        .and_then(|v| value_as_name(ctx, v))
        .and_then(|s| parse_color(&s))
    {
        style = style.bg(bg);
    }
    if hash_get(ctx, h, c"bold").is_some_and(Value::is_truthy) {
        style = style.add_modifier(Modifier::BOLD);
    }
    if hash_get(ctx, h, c"italic").is_some_and(Value::is_truthy) {
        style = style.add_modifier(Modifier::ITALIC);
    }
    if hash_get(ctx, h, c"dim").is_some_and(Value::is_truthy) {
        style = style.add_modifier(Modifier::DIM);
    }
    if hash_get(ctx, h, c"underlined").is_some_and(Value::is_truthy) {
        style = style.add_modifier(Modifier::UNDERLINED);
    }
    if hash_get(ctx, h, c"reversed").is_some_and(Value::is_truthy) {
        style = style.add_modifier(Modifier::REVERSED);
    }
    style
}

fn parse_constraint(ctx: Context, h: Value) -> Constraint {
    if let Some(n) = hash_get(ctx, h, c"height")
        .or_else(|| hash_get(ctx, h, c"width"))
        .or_else(|| hash_get(ctx, h, c"length"))
        .and_then(value_as_u16)
    {
        return Constraint::Length(n);
    }
    if let Some(n) = hash_get(ctx, h, c"flex").and_then(value_as_u16) {
        return Constraint::Fill(n.max(1));
    }
    if let Some(n) = hash_get(ctx, h, c"percent").and_then(value_as_u16) {
        return Constraint::Percentage(n.min(100));
    }
    if let Some(n) = hash_get(ctx, h, c"min").and_then(value_as_u16) {
        return Constraint::Min(n);
    }
    if let Some(n) = hash_get(ctx, h, c"max").and_then(value_as_u16) {
        return Constraint::Max(n);
    }
    Constraint::Fill(1)
}

fn parse_border(ctx: Context, h: Value) -> BorderKind {
    let Some(v) = hash_get(ctx, h, c"border") else {
        return if hash_get(ctx, h, c"title").is_some() {
            BorderKind::Rounded
        } else {
            BorderKind::None
        };
    };
    if let Some(b) = v.as_bool() {
        return if b {
            BorderKind::Rounded
        } else {
            BorderKind::None
        };
    }
    match value_as_name(ctx, v)
        .unwrap_or_default()
        .to_ascii_lowercase()
        .as_str()
    {
        "none" => BorderKind::None,
        "plain" | "all" => BorderKind::Plain,
        _ => BorderKind::Rounded,
    }
}

fn parse_padding(ctx: Context, h: Value) -> Padding {
    let Some(v) = hash_get(ctx, h, c"padding") else {
        return Padding::ZERO;
    };
    if let Some(n) = value_as_u16(v) {
        return Padding::uniform(n);
    }
    if v.is_hash() {
        let left = hash_get(ctx, v, c"left")
            .and_then(value_as_u16)
            .unwrap_or(0);
        let right = hash_get(ctx, v, c"right")
            .and_then(value_as_u16)
            .unwrap_or(0);
        let top = hash_get(ctx, v, c"top").and_then(value_as_u16).unwrap_or(0);
        let bottom = hash_get(ctx, v, c"bottom")
            .and_then(value_as_u16)
            .unwrap_or(0);
        return Padding::new(left, right, top, bottom);
    }
    Padding::ZERO
}

fn parse_props(ctx: Context, h: Value) -> NodeProps {
    NodeProps {
        constraint: parse_constraint(ctx, h),
        border: parse_border(ctx, h),
        title: hash_get(ctx, h, c"title").map(|v| ctx.value_to_string(v)),
        border_style: parse_style(ctx, hash_get(ctx, h, c"border_style")),
        style: parse_style(ctx, hash_get(ctx, h, c"style")),
        padding: parse_padding(ctx, h),
    }
}

fn parse_styled_line(ctx: Context, val: Value) -> StyledLine {
    let _arena = ctx.arena_guard();
    if val.is_array() {
        let len = ctx.array_len(val);
        let mut spans = Vec::with_capacity(len);
        for i in 0..len {
            let item = ctx.array_get(val, i);
            if item.is_hash() {
                let text = hash_get(ctx, item, c"text")
                    .map(|v| ctx.value_to_string(v))
                    .unwrap_or_default();
                let style = parse_style(ctx, hash_get(ctx, item, c"style"));
                spans.push(StyledSpan { text, style });
            } else {
                spans.push(StyledSpan {
                    text: ctx.value_to_string(item),
                    style: Style::default(),
                });
            }
        }
        return StyledLine { spans };
    }

    if val.is_hash() {
        let text = hash_get(ctx, val, c"text")
            .map(|v| ctx.value_to_string(v))
            .unwrap_or_default();
        let style = parse_style(ctx, hash_get(ctx, val, c"style"));
        return StyledLine {
            spans: vec![StyledSpan { text, style }],
        };
    }

    StyledLine {
        spans: vec![StyledSpan {
            text: ctx.value_to_string(val),
            style: Style::default(),
        }],
    }
}

fn parse_lines(ctx: Context, h: Value) -> Vec<StyledLine> {
    if let Some(lines_val) = hash_get(ctx, h, c"lines")
        && lines_val.is_array()
    {
        let len = ctx.array_len(lines_val);
        let mut out = Vec::with_capacity(len);
        for i in 0..len {
            out.push(parse_styled_line(ctx, ctx.array_get(lines_val, i)));
        }
        return out;
    }

    if let Some(content) = hash_get(ctx, h, c"content").or_else(|| hash_get(ctx, h, c"text")) {
        let text = ctx.value_to_string(content);
        return text
            .split('\n')
            .map(|line| StyledLine {
                spans: vec![StyledSpan {
                    text: line.to_owned(),
                    style: Style::default(),
                }],
            })
            .collect();
    }

    Vec::new()
}

fn parse_children(ctx: Context, h: Value) -> Result<Vec<UiNode>, String> {
    let Some(ary) = hash_get(ctx, h, c"children") else {
        return Ok(Vec::new());
    };
    if !ary.is_array() {
        return Err("node `children` must be an Array".to_owned());
    }
    let len = ctx.array_len(ary);
    let mut children = Vec::with_capacity(len);
    for i in 0..len {
        children.push(parse_node(ctx, ctx.array_get(ary, i))?);
    }
    Ok(children)
}

/// Parse an mruby Hash tree into a [`UiNode`].
///
/// # Errors
/// Returns an error string if the value is not a Hash or contains an unknown node type.
pub fn parse_node(ctx: Context, val: Value) -> Result<UiNode, String> {
    if !val.is_hash() {
        return Err("TUI node must be a Hash".to_owned());
    }
    let node_type = hash_get(ctx, val, c"type")
        .and_then(|v| value_as_name(ctx, v))
        .unwrap_or_else(|| "text".to_owned());
    let props = parse_props(ctx, val);

    match node_type.to_ascii_lowercase().as_str() {
        "vstack" | "column" => Ok(UiNode::VStack {
            children: parse_children(ctx, val)?,
            props,
        }),
        "hstack" | "row" => Ok(UiNode::HStack {
            children: parse_children(ctx, val)?,
            props,
        }),
        "overlay" => {
            let base_val = hash_get(ctx, val, c"base")
                .ok_or_else(|| "overlay node requires `:base`".to_owned())?;
            let modal_val = hash_get(ctx, val, c"modal")
                .ok_or_else(|| "overlay node requires `:modal`".to_owned())?;
            let width_pct = hash_get(ctx, val, c"modal_width_pct")
                .and_then(value_as_u16)
                .unwrap_or(60)
                .clamp(10, 100);
            let height_pct = hash_get(ctx, val, c"modal_height_pct")
                .and_then(value_as_u16)
                .unwrap_or(40)
                .clamp(10, 100);
            Ok(UiNode::Overlay {
                base: Box::new(parse_node(ctx, base_val)?),
                modal: Box::new(parse_node(ctx, modal_val)?),
                width_pct,
                height_pct,
                props,
            })
        }
        "text" | "paragraph" | "scroll_text" => {
            let wrap = hash_get(ctx, val, c"wrap").is_none_or(Value::is_truthy);
            let scroll_y = hash_get(ctx, val, c"scroll")
                .or_else(|| hash_get(ctx, val, c"scroll_y"))
                .and_then(value_as_u16)
                .unwrap_or(0);
            let scroll_x = hash_get(ctx, val, c"scroll_x")
                .and_then(value_as_u16)
                .unwrap_or(0);
            let alignment = match hash_get(ctx, val, c"align")
                .and_then(|v| value_as_name(ctx, v))
                .unwrap_or_default()
                .to_ascii_lowercase()
                .as_str()
            {
                "center" => Alignment::Center,
                "right" => Alignment::Right,
                _ => Alignment::Left,
            };
            Ok(UiNode::Paragraph {
                lines: parse_lines(ctx, val),
                wrap,
                scroll: (scroll_y, scroll_x),
                alignment,
                props,
            })
        }
        "list" => Ok(parse_list_node(ctx, val, props)),
        "input" => Ok(parse_input_node(ctx, val, props)),
        "spacer" => Ok(UiNode::Spacer { props }),
        other => Err(format!("unknown TUI node type `{other}`")),
    }
}

fn parse_list_node(ctx: Context, val: Value, props: NodeProps) -> UiNode {
    let items = if let Some(items_val) = hash_get(ctx, val, c"items")
        && items_val.is_array()
    {
        let len = ctx.array_len(items_val);
        let mut out = Vec::with_capacity(len);
        for i in 0..len {
            out.push(parse_styled_line(ctx, ctx.array_get(items_val, i)));
        }
        out
    } else {
        Vec::new()
    };
    let selected = hash_get(ctx, val, c"selected")
        .and_then(Value::as_i64)
        .and_then(|n| usize::try_from(n).ok());
    let highlight_style = hash_get(ctx, val, c"highlight_style").map_or_else(
        || Style::default().add_modifier(Modifier::REVERSED),
        |v| parse_style(ctx, Some(v)),
    );
    let highlight_symbol = hash_get(ctx, val, c"highlight_symbol").map(|v| ctx.value_to_string(v));
    UiNode::List {
        items,
        selected,
        highlight_style,
        highlight_symbol,
        props,
    }
}

fn parse_input_node(ctx: Context, val: Value, props: NodeProps) -> UiNode {
    let text = hash_get(ctx, val, c"text")
        .map(|v| ctx.value_to_string(v))
        .unwrap_or_default();
    let placeholder = hash_get(ctx, val, c"placeholder").map(|v| ctx.value_to_string(v));
    let cursor_col = hash_get(ctx, val, c"cursor")
        .or_else(|| hash_get(ctx, val, c"cursor_col"))
        .and_then(value_as_u16);
    let cursor_row = hash_get(ctx, val, c"cursor_row").and_then(value_as_u16);
    let scroll = hash_get(ctx, val, c"scroll")
        .or_else(|| hash_get(ctx, val, c"scroll_y"))
        .and_then(value_as_u16)
        .unwrap_or(0);
    let show_cursor = hash_get(ctx, val, c"show_cursor").is_none_or(Value::is_truthy);
    UiNode::Input {
        text,
        placeholder,
        cursor_col,
        cursor_row,
        scroll,
        show_cursor,
        props,
    }
}
