//! PhpStorm's treatment of comments: their colors in PHP files, and the "rendered view"
//! that shows a `/** … */` doc comment as formatted text.

use std::{ops::Range, path::Path, sync::Arc};

use collections::HashSet;
use gpui::{AnyElement, Context, Entity, Window, prelude::*, rgb};
use markdown::{Markdown, MarkdownElement, MarkdownStyle};
use multi_buffer::{Anchor, MultiBufferOffset, MultiBufferRow, MultiBufferSnapshot, ToPoint as _};
use settings::Settings as _;
use text::Point;
use theme::ActiveTheme as _;
use theme_settings::ThemeSettings;
use ui::{Tooltip, prelude::*};

use crate::{
    Editor, SelectionEffects, ToggleRenderedView,
    display_map::{
        BlockContext, BlockPlacement, BlockProperties, BlockStyle, CustomBlockId, HighlightKey,
        RenderBlock,
    },
    hover_popover::hover_markdown_style,
};

// PhpStorm's colors for the two gutter icons.
const RENDER_ICON_COLOR: u32 = 0xff8a65;
const EDIT_ICON_COLOR: u32 = 0x54d0e0;
const LARGEST_COLORED_FILE: usize = 1024 * 1024;

pub(crate) struct RenderedDocComment {
    block_id: CustomBlockId,
    range: Range<Anchor>,
    source: String,
}

impl Editor {
    pub fn toggle_rendered_view(
        &mut self,
        _: &ToggleRenderedView,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let snapshot = self.buffer.read(cx).snapshot(cx);
        let cursor_row = self
            .selections
            .newest_anchor()
            .head()
            .to_point(&snapshot)
            .row;
        if let Some(start_row) = nearest_doc_comment(&snapshot, cursor_row) {
            self.toggle_doc_comment_at_row(start_row, window, cx);
        }
    }

    pub(crate) fn toggle_doc_comment_at_row(
        &mut self,
        start_row: u32,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.buffer.read(cx).as_singleton().is_none() {
            return;
        }
        let snapshot = self.buffer.read(cx).snapshot(cx);
        if let Some(rendered) = self
            .rendered_doc_comments
            .iter()
            .find(|rendered| rendered.range.start.to_point(&snapshot).row == start_row)
        {
            let block_id = rendered.block_id;
            self.show_doc_comment_source(block_id, cx);
            return;
        }

        let Some(end_row) = doc_comment_end_row(&snapshot, start_row) else {
            return;
        };
        let start = Point::new(start_row, 0);
        let end = Point::new(end_row, snapshot.line_len(MultiBufferRow(end_row)));
        let source = snapshot.text_for_range(start..end).collect::<String>();
        self.unfold_ranges(&[start..end], false, false, cx);

        // A cursor left inside the comment would edit text that is no longer visible.
        let holds_selection = self.selections.disjoint_anchors().iter().any(|selection| {
            selection.start.to_point(&snapshot).row <= end_row
                && selection.end.to_point(&snapshot).row >= start_row
        });
        if holds_selection {
            let target = if end_row < snapshot.max_point().row {
                Some(Point::new(end_row + 1, 0))
            } else {
                start_row.checked_sub(1).map(|row| Point::new(row, 0))
            };
            if let Some(target) = target {
                self.change_selections(SelectionEffects::no_scroll(), window, cx, |selections| {
                    selections.select_ranges([target..target])
                });
            }
        }

        let language_registry = self
            .project
            .as_ref()
            .map(|project| project.read(cx).languages().clone());
        let markdown = cx.new(|cx| {
            Markdown::new(
                doc_comment_markdown(&source).into(),
                language_registry,
                None,
                cx,
            )
        });
        let range = snapshot.anchor_after(start)..snapshot.anchor_before(end);
        let block = BlockProperties {
            placement: BlockPlacement::Replace(range.start..=range.end),
            height: Some(end_row - start_row + 1),
            style: BlockStyle::Sticky,
            render: render_doc_comment(markdown, range.start, cx),
            priority: 0,
        };
        if let Some(block_id) = self.insert_blocks([block], None, cx).into_iter().next() {
            self.rendered_doc_comments.push(RenderedDocComment {
                block_id,
                range,
                source,
            });
        }
    }

    fn show_doc_comment_source(&mut self, block_id: CustomBlockId, cx: &mut Context<Self>) {
        self.rendered_doc_comments
            .retain(|rendered| rendered.block_id != block_id);
        self.remove_blocks(HashSet::from_iter([block_id]), None, cx);
    }

    /// The rendered text is a copy, so it is dropped as soon as the source changes.
    pub(crate) fn discard_stale_rendered_doc_comments(&mut self, cx: &mut Context<Self>) {
        if self.rendered_doc_comments.is_empty() {
            return;
        }
        let snapshot = self.buffer.read(cx).snapshot(cx);
        let stale = self
            .rendered_doc_comments
            .iter()
            .filter(|rendered| {
                snapshot
                    .text_for_range(rendered.range.clone())
                    .collect::<String>()
                    != rendered.source
            })
            .map(|rendered| rendered.block_id)
            .collect::<Vec<_>>();
        for block_id in stale {
            self.show_doc_comment_source(block_id, cx);
        }
    }

    /// Colors the comments of a PHP file as PhpStorm does, with doc comments set apart.
    /// The PHP grammar captures both kinds alike, and without it neither is colored.
    pub(crate) fn refresh_comment_colors(&mut self, cx: &mut Context<Self>) {
        if !self.mode.is_full() {
            return;
        }
        let is_php = self.buffer.read(cx).as_singleton().is_some_and(|buffer| {
            // A file opened on its own has an empty worktree path, so ask for its name.
            buffer.read(cx).file().is_some_and(|file| {
                Path::new(file.file_name(cx))
                    .extension()
                    .is_some_and(|extension| extension == "php")
            })
        });
        if !is_php {
            return;
        }

        let snapshot = self.buffer.read(cx).snapshot(cx);
        let mut doc_ranges = Vec::new();
        let mut plain_ranges = Vec::new();
        if snapshot.len().0 <= LARGEST_COLORED_FILE {
            let text = snapshot.text();
            for (range, is_doc) in comment_ranges(&text) {
                let range = snapshot.anchor_after(MultiBufferOffset(range.start))
                    ..snapshot.anchor_before(MultiBufferOffset(range.end));
                if is_doc {
                    doc_ranges.push(range);
                } else {
                    plain_ranges.push(range);
                }
            }
        }

        for (key, name, ranges) in [
            (HighlightKey::DocComment, "comment.doc", doc_ranges),
            (HighlightKey::PlainComment, "comment", plain_ranges),
        ] {
            match cx.theme().syntax().style_for_name(name) {
                Some(style) if !ranges.is_empty() => self.highlight_text(key, ranges, style, cx),
                _ => self.clear_highlights(key, cx),
            }
        }
    }

    /// The first buffer row of every doc comment that is shown rendered.
    pub(crate) fn rendered_doc_comment_rows(&self, snapshot: &MultiBufferSnapshot) -> HashSet<u32> {
        self.rendered_doc_comments
            .iter()
            .map(|rendered| rendered.range.start.to_point(snapshot).row)
            .collect()
    }

    pub(crate) fn render_doc_comment_toggle(
        &self,
        start_row: u32,
        cx: &mut Context<Self>,
    ) -> IconButton {
        IconButton::new(
            ("render_doc_comment", start_row as usize),
            IconName::ReaderMode,
        )
        .icon_size(IconSize::Medium)
        .size(ui::ButtonSize::None)
        .icon_color(Color::Custom(rgb(RENDER_ICON_COLOR).into()))
        .tooltip(Tooltip::text("Toggle Rendered View"))
        .on_click(cx.listener(move |editor, _, window, cx| {
            editor.toggle_doc_comment_at_row(start_row, window, cx);
        }))
    }
}

fn render_doc_comment(
    markdown: Entity<Markdown>,
    start: Anchor,
    cx: &mut Context<Editor>,
) -> RenderBlock {
    let editor = cx.weak_entity();
    Arc::new(move |cx: &mut BlockContext| -> AnyElement {
        let color = cx
            .theme()
            .syntax()
            .style_for_name("comment.doc")
            .and_then(|style| style.color)
            .unwrap_or(cx.theme().colors().text_muted);
        let style = doc_comment_style(color, cx.window, cx.app);
        let gutter = cx.margins.gutter;
        let editor = editor.clone();

        h_flex()
            .id(cx.block_id)
            .w_full()
            .items_start()
            .pr(cx.margins.right)
            .child(
                div()
                    .flex_none()
                    .w(gutter.full_width())
                    .pt_1()
                    .pl(gutter.width - gutter.right_padding)
                    .child(
                        h_flex()
                            .w(gutter.trailing_buttons_width)
                            .justify_end()
                            .child(
                                IconButton::new("edit_doc_comment", IconName::Pencil)
                                    .icon_size(IconSize::Medium)
                                    .size(ui::ButtonSize::None)
                                    .icon_color(Color::Custom(rgb(EDIT_ICON_COLOR).into()))
                                    .tooltip(Tooltip::text("Toggle Rendered View"))
                                    .on_click(move |_, _, cx| {
                                        editor
                                            .update(cx, |editor, cx| {
                                                let snapshot = editor.buffer.read(cx).snapshot(cx);
                                                let row = start.to_point(&snapshot).row;
                                                if let Some(block_id) = editor
                                                    .rendered_doc_comments
                                                    .iter()
                                                    .find(|rendered| {
                                                        rendered.range.start.to_point(&snapshot).row
                                                            == row
                                                    })
                                                    .map(|rendered| rendered.block_id)
                                                {
                                                    editor.show_doc_comment_source(block_id, cx);
                                                }
                                            })
                                            .ok();
                                    }),
                            ),
                    ),
            )
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .max_w(cx.em_width * 96.)
                    .my_1()
                    .pl_3()
                    .border_l_2()
                    .border_color(color.opacity(0.4))
                    .child(MarkdownElement::new(markdown.clone(), style)),
            )
            .into_any_element()
    })
}

fn doc_comment_style(color: gpui::Hsla, window: &Window, cx: &App) -> MarkdownStyle {
    let mut style = hover_markdown_style(window, cx);
    style.base_text_style.color = color;
    style.base_text_style.font_size = ThemeSettings::get_global(cx).buffer_font_size(cx).into();
    style.inline_code.color = Some(cx.theme().colors().editor_foreground);
    style.inline_code.background_color = Some(cx.theme().colors().element_background);
    style
}

/// The byte ranges of the comments that start their line, each marked as a doc comment
/// or not. Comments trailing code are left to the grammar, which can tell them from strings.
fn comment_ranges(text: &str) -> Vec<(Range<usize>, bool)> {
    let mut ranges = Vec::new();
    let mut open_block: Option<bool> = None;
    let mut line_start = 0;
    for line in text.split_inclusive('\n') {
        let content = line.trim();
        let start = line_start + (line.len() - line.trim_start().len());
        line_start += line.len();

        let (is_doc, search_from) = if let Some(is_doc) = open_block {
            (is_doc, 0)
        } else if content.starts_with("/*") {
            (
                content.starts_with("/**") && !content.starts_with("/**/"),
                2,
            )
        } else {
            let is_line_comment = content.starts_with("//")
                || (content.starts_with('#') && !content.starts_with("#["));
            if is_line_comment {
                ranges.push((start..start + content.len(), false));
            }
            continue;
        };

        let close = content
            .get(search_from..)
            .and_then(|rest| rest.find("*/"))
            .map(|index| search_from + index + 2);
        open_block = close.is_none().then_some(is_doc);
        let length = close.unwrap_or(content.len());
        if length > 0 {
            ranges.push((start..start + length, is_doc));
        }
    }
    ranges
}

fn line_text(snapshot: &MultiBufferSnapshot, row: u32) -> String {
    let end = Point::new(row, snapshot.line_len(MultiBufferRow(row)));
    snapshot.text_for_range(Point::new(row, 0)..end).collect()
}

/// The last row of the doc comment that starts on `start_row`, if one does and
/// nothing but the comment is on its rows.
pub(crate) fn doc_comment_end_row(snapshot: &MultiBufferSnapshot, start_row: u32) -> Option<u32> {
    let first_line = line_text(snapshot, start_row);
    let first_line = first_line.trim_start().strip_prefix("/**")?;
    if first_line.starts_with('/') {
        return None;
    }

    for row in start_row..=snapshot.max_point().row {
        let line = if row == start_row {
            first_line.to_string()
        } else {
            line_text(snapshot, row)
        };
        if let Some(close) = line.find("*/") {
            return line[close + 2..].trim().is_empty().then_some(row);
        }
    }
    None
}

/// The doc comment holding `cursor_row`, else the closest one above it, else below.
fn nearest_doc_comment(snapshot: &MultiBufferSnapshot, cursor_row: u32) -> Option<u32> {
    let is_doc_comment = |row: &u32| doc_comment_end_row(snapshot, *row).is_some();
    (0..=cursor_row)
        .rev()
        .find(is_doc_comment)
        .or_else(|| (cursor_row + 1..=snapshot.max_point().row).find(is_doc_comment))
}

fn doc_comment_markdown(source: &str) -> String {
    let mut markdown = String::new();
    let mut in_code = false;
    for line in source.lines() {
        let line = line.trim();
        let line = line.strip_prefix("/**").unwrap_or(line);
        let line = line.strip_suffix("*/").unwrap_or(line);
        let line = line.strip_prefix('*').unwrap_or(line);
        let line = line.strip_prefix(' ').unwrap_or(line).trim_end();

        let tag = line.strip_prefix('@').map(|tag| {
            let (name, rest) = tag.split_once(char::is_whitespace).unwrap_or((tag, ""));
            (name, rest.trim_start())
        });
        let text = match tag {
            Some((name, rest)) => {
                markdown.push('\n');
                markdown.push_str("**@");
                markdown.push_str(name);
                markdown.push_str("** ");
                rest
            }
            None => line,
        };
        // Types such as `Collection<User>` would otherwise be dropped as HTML tags.
        for character in text.chars() {
            match character {
                '`' => in_code = !in_code,
                '<' if !in_code => markdown.push('\\'),
                _ => {}
            }
            markdown.push(character);
        }
        markdown.push('\n');
    }
    markdown.trim().to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_comments_and_tells_doc_comments_apart() {
        let text = "<?php\n  /**\n   * Docs\n   */\n  // note\n$a = '//'; /* x */\n#[Attribute]\n";
        let comments = comment_ranges(text)
            .into_iter()
            .map(|(range, is_doc)| (&text[range], is_doc))
            .collect::<Vec<_>>();
        assert_eq!(
            comments,
            [
                ("/**", true),
                ("* Docs", true),
                ("*/", true),
                ("// note", false),
            ]
        );
    }

    #[test]
    fn converts_a_doc_comment_to_markdown() {
        let source = "/**\n * Sends a `Randomizer<int>` code\n * to a phone.\n *\n * @param Collection<User> $users\n * @return void\n */";
        assert_eq!(
            doc_comment_markdown(source),
            "Sends a `Randomizer<int>` code\nto a phone.\n\n\n**@param** Collection\\<User> $users\n\n**@return** void"
        );
        assert_eq!(doc_comment_markdown("/** One line. */"), "One line.");
    }
}
