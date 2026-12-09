//! Pure `ratatui` renderer translating [`UiNode`] trees onto a [`Frame`].

use ratatui::Frame;
use ratatui::layout::{Constraint, Direction, Layout, Position, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Clear, List, ListItem, ListState, Paragraph, Wrap};
use unicode_width::UnicodeWidthStr;

use crate::tree::{BorderKind, NodeProps, StyledLine, UiNode};

fn build_block(props: &NodeProps) -> Block<'_> {
    let mut block = Block::default()
        .borders(props.border.borders())
        .border_type(props.border.border_type())
        .border_style(props.border_style)
        .style(props.style)
        .padding(props.padding);
    if let Some(ref title) = props.title {
        block = block.title(title.as_str());
    }
    block
}

fn has_chrome(props: &NodeProps) -> bool {
    !matches!(props.border, BorderKind::None)
        || props.title.is_some()
        || props.padding != ratatui::widgets::Padding::ZERO
}

fn to_ratatui_line(line: &StyledLine) -> Line<'_> {
    let spans: Vec<Span<'_>> = line
        .spans
        .iter()
        .map(|s| Span::styled(s.text.as_str(), s.style))
        .collect();
    Line::from(spans)
}

fn centered_rect(area: Rect, width_pct: u16, height_pct: u16) -> Rect {
    let vertical = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Percentage((100 - height_pct) / 2),
            Constraint::Percentage(height_pct),
            Constraint::Percentage((100 - height_pct) / 2),
        ])
        .split(area);
    Layout::default()
        .direction(Direction::Horizontal)
        .constraints([
            Constraint::Percentage((100 - width_pct) / 2),
            Constraint::Percentage(width_pct),
            Constraint::Percentage((100 - width_pct) / 2),
        ])
        .split(vertical[1])[1]
}

/// Render a declarative [`UiNode`] tree onto `frame` inside `area`.
pub fn render_node(frame: &mut Frame<'_>, area: Rect, node: &UiNode) {
    if area.width == 0 || area.height == 0 {
        return;
    }

    match node {
        UiNode::VStack { children, props } => {
            let inner = render_container_chrome(frame, area, props);
            render_stack(frame, inner, Direction::Vertical, children);
        }
        UiNode::HStack { children, props } => {
            let inner = render_container_chrome(frame, area, props);
            render_stack(frame, inner, Direction::Horizontal, children);
        }
        UiNode::Overlay {
            base,
            modal,
            width_pct,
            height_pct,
            ..
        } => {
            render_node(frame, area, base);
            let modal_area = centered_rect(area, *width_pct, *height_pct);
            frame.render_widget(Clear, modal_area);
            render_node(frame, modal_area, modal);
        }
        UiNode::Paragraph {
            lines,
            wrap,
            scroll,
            alignment,
            props,
        } => {
            let text_lines: Vec<Line<'_>> = lines.iter().map(to_ratatui_line).collect();
            let mut para = Paragraph::new(text_lines)
                .style(props.style)
                .alignment(*alignment)
                .scroll(*scroll);
            if *wrap {
                para = para.wrap(Wrap { trim: false });
            }
            if has_chrome(props) {
                para = para.block(build_block(props));
            }
            frame.render_widget(para, area);
        }
        UiNode::List {
            items,
            selected,
            highlight_style,
            highlight_symbol,
            props,
        } => {
            let list_items: Vec<ListItem<'_>> = items
                .iter()
                .map(|line| ListItem::new(to_ratatui_line(line)))
                .collect();
            let mut list = List::new(list_items)
                .style(props.style)
                .highlight_style(*highlight_style);
            if let Some(sym) = highlight_symbol {
                list = list.highlight_symbol(sym.as_str());
            }
            if has_chrome(props) {
                list = list.block(build_block(props));
            }
            let mut state = ListState::default();
            state.select(*selected);
            frame.render_stateful_widget(list, area, &mut state);
        }
        UiNode::Input {
            text,
            placeholder,
            cursor_col,
            cursor_row,
            scroll,
            show_cursor,
            props,
        } => render_input(
            frame,
            area,
            text,
            placeholder.as_deref(),
            *cursor_col,
            *cursor_row,
            *scroll,
            *show_cursor,
            props,
        ),
        UiNode::Spacer { props } => {
            if has_chrome(props) || props.style != Style::default() {
                frame.render_widget(build_block(props), area);
            }
        }
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "private helper directly destructuring UiNode::Input fields"
)]
fn render_input(
    frame: &mut Frame<'_>,
    area: Rect,
    text: &str,
    placeholder: Option<&str>,
    cursor_col: Option<u16>,
    cursor_row: Option<u16>,
    scroll: u16,
    show_cursor: bool,
    props: &NodeProps,
) {
    let block = has_chrome(props).then(|| build_block(props));
    let inner = block.as_ref().map_or(area, |b| b.inner(area));

    let raw_lines: Vec<&str> = text.split('\n').collect();
    let content_lines: Vec<Line<'_>> = if text.is_empty()
        && let Some(ph) = placeholder
    {
        vec![Line::from(Span::styled(
            ph,
            Style::default()
                .fg(Color::DarkGray)
                .add_modifier(Modifier::ITALIC),
        ))]
    } else {
        raw_lines.iter().map(|l| Line::from(*l)).collect()
    };

    let mut para = Paragraph::new(content_lines)
        .style(props.style)
        .scroll((scroll, 0));
    if let Some(b) = block {
        para = para.block(b);
    }
    frame.render_widget(para, area);

    if show_cursor && inner.width > 0 && inner.height > 0 {
        let default_row = u16::try_from(raw_lines.len().saturating_sub(1)).unwrap_or(u16::MAX);
        let default_col = raw_lines
            .last()
            .map_or(0, |l| u16::try_from(l.width()).unwrap_or(u16::MAX));
        let abs_row = cursor_row.unwrap_or(default_row);
        let row_offset = abs_row
            .saturating_sub(scroll)
            .min(inner.height.saturating_sub(1));
        let col_offset = cursor_col
            .unwrap_or(default_col)
            .min(inner.width.saturating_sub(1));
        frame.set_cursor_position(Position::new(
            inner.x.saturating_add(col_offset),
            inner.y.saturating_add(row_offset),
        ));
    }
}

fn render_container_chrome(frame: &mut Frame<'_>, area: Rect, props: &NodeProps) -> Rect {
    if has_chrome(props) {
        let block = build_block(props);
        let inner = block.inner(area);
        frame.render_widget(block, area);
        inner
    } else {
        area
    }
}

fn render_stack(frame: &mut Frame<'_>, area: Rect, direction: Direction, children: &[UiNode]) {
    if children.is_empty() {
        return;
    }
    let constraints: Vec<Constraint> = children.iter().map(|c| c.props().constraint).collect();
    let chunks = Layout::default()
        .direction(direction)
        .constraints(constraints)
        .split(area);
    for (child, chunk) in children.iter().zip(chunks.iter()) {
        render_node(frame, *chunk, child);
    }
}
