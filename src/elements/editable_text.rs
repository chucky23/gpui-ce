use crate::{
    App, Bounds, ClipboardItem, ContentMask, Context, CursorStyle, Element, ElementId,
    ElementInputHandler, Entity, EntityInputHandler, EventEmitter, FocusHandle, Focusable,
    GlobalElementId, Hitbox, HitboxBehavior, Hsla, InspectorElementId, IntoElement, KeyDownEvent,
    LayoutId, Length, MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent, Pixels, Point,
    SharedString, Style, StyleRefinement, Styled, TextAlign, TextRun, UTF16Selection,
    UnderlineStyle, Window, WrappedLine, fill, hsla, point, px, size,
};
use refineable::Refineable as _;
use smallvec::SmallVec;
use std::ops::Range;
use unicode_segmentation::UnicodeSegmentation;

const MAX_UNDO_HISTORY: usize = 256;

/// Events emitted by [`EditableTextState`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum EditableTextEvent {
    /// Text content changed.
    Changed,
    /// User pressed Enter in a single-line input (or Cmd/Ctrl+Enter in multi-line).
    Submitted,
    /// The input gained keyboard focus.
    Focus,
    /// The input lost keyboard focus.
    Blur,
}

#[derive(Clone, Debug)]
struct EditSnapshot {
    text: String,
    selected_range: Range<usize>,
    selection_reversed: bool,
}

struct CachedTextLayout {
    lines: SmallVec<[WrappedLine; 1]>,
    line_byte_starts: SmallVec<[usize; 4]>,
    line_height: Pixels,
    bounds: Bounds<Pixels>,
    display_len: usize,
}

/// Headless state entity backing [`EditableText`] (`text_input` / `text_area`).
///
/// Implements [`EntityInputHandler`] with exact UTF-16 IME geometry, UAX #29 grapheme and word
/// navigation, multi-line wrapping, auto-scroll to caret, undo/redo history, and clipboard actions,
/// without imposing any visual theme or chrome.
pub struct EditableTextState {
    focus_handle: FocusHandle,
    text: String,
    placeholder: SharedString,
    multi_line: bool,
    disabled: bool,
    read_only: bool,
    mask_char: Option<char>,
    selected_range: Range<usize>,
    selection_reversed: bool,
    marked_range: Option<Range<usize>>,
    scroll_offset: Point<Pixels>,
    is_selecting: bool,
    undo_stack: Vec<EditSnapshot>,
    redo_stack: Vec<EditSnapshot>,
    last_layout: Option<CachedTextLayout>,
}

impl EventEmitter<EditableTextEvent> for EditableTextState {}

impl Focusable for EditableTextState {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl EditableTextState {
    /// Creates a new single-line editable text state.
    pub fn single_line(cx: &mut Context<Self>) -> Self {
        Self::new(false, cx)
    }

    /// Creates a new multi-line editable text state.
    pub fn multi_line(cx: &mut Context<Self>) -> Self {
        Self::new(true, cx)
    }

    fn new(multi_line: bool, cx: &mut Context<Self>) -> Self {
        Self {
            focus_handle: cx.focus_handle(),
            text: String::new(),
            placeholder: SharedString::default(),
            multi_line,
            disabled: false,
            read_only: false,
            mask_char: None,
            selected_range: 0..0,
            selection_reversed: false,
            marked_range: None,
            scroll_offset: Point::default(),
            is_selecting: false,
            undo_stack: Vec::new(),
            redo_stack: Vec::new(),
            last_layout: None,
        }
    }

    /// Returns whether this state allows multiple lines.
    pub fn is_multi_line(&self) -> bool {
        self.multi_line
    }

    /// Returns the current text content.
    pub fn text(&self) -> &str {
        &self.text
    }

    /// Sets the placeholder text displayed when empty.
    pub fn set_placeholder(
        &mut self,
        placeholder: impl Into<SharedString>,
        cx: &mut Context<Self>,
    ) {
        self.placeholder = placeholder.into();
        cx.notify();
    }

    /// Sets whether the field is disabled.
    pub fn set_disabled(&mut self, disabled: bool, cx: &mut Context<Self>) {
        self.disabled = disabled;
        cx.notify();
    }

    /// Sets whether the field is read-only (selectable/copyable, not editable).
    pub fn set_read_only(&mut self, read_only: bool, cx: &mut Context<Self>) {
        self.read_only = read_only;
        cx.notify();
    }

    /// Masks rendered characters (for password inputs) while preserving logical text.
    pub fn set_mask_char(&mut self, mask_char: Option<char>, cx: &mut Context<Self>) {
        self.mask_char = mask_char;
        cx.notify();
    }

    /// Replaces the entire text content programmatically and moves the caret to the end.
    pub fn set_text(&mut self, text: impl Into<String>, cx: &mut Context<Self>) {
        let mut text = text.into();
        if !self.multi_line {
            text = sanitize_single_line(&text);
        }
        self.text = text;
        let end = self.text.len();
        self.selected_range = end..end;
        self.selection_reversed = false;
        self.marked_range = None;
        self.undo_stack.clear();
        self.redo_stack.clear();
        cx.emit(EditableTextEvent::Changed);
        cx.notify();
    }

    /// Returns the active UTF-8 byte selection range.
    pub fn selected_range(&self) -> Range<usize> {
        self.selected_range.clone()
    }

    /// Sets the UTF-8 byte selection range (clamped to valid character boundaries).
    pub fn set_selected_range(&mut self, range: Range<usize>, cx: &mut Context<Self>) {
        let start = self.clamp_to_char_boundary(range.start);
        let end = self.clamp_to_char_boundary(range.end).max(start);
        self.selected_range = start..end;
        self.selection_reversed = false;
        cx.notify();
    }

    /// Returns the UTF-8 byte offset of the active caret (focus end of selection).
    pub fn cursor_offset(&self) -> usize {
        if self.selection_reversed {
            self.selected_range.start
        } else {
            self.selected_range.end
        }
    }

    /// Selects the entire text.
    pub fn select_all(&mut self, cx: &mut Context<Self>) {
        self.selected_range = 0..self.text.len();
        self.selection_reversed = false;
        cx.notify();
    }

    /// Undoes the last edit operation, returning `true` if history was restored.
    pub fn undo(&mut self, cx: &mut Context<Self>) -> bool {
        if self.disabled || self.read_only {
            return false;
        }
        let Some(previous) = self.undo_stack.pop() else {
            return false;
        };
        self.redo_stack.push(self.snapshot());
        self.text = previous.text;
        self.selected_range = previous.selected_range;
        self.selection_reversed = previous.selection_reversed;
        self.marked_range = None;
        cx.emit(EditableTextEvent::Changed);
        cx.notify();
        true
    }

    /// Redoes the last undone edit operation, returning `true` if history was restored.
    pub fn redo(&mut self, cx: &mut Context<Self>) -> bool {
        if self.disabled || self.read_only {
            return false;
        }
        let Some(next) = self.redo_stack.pop() else {
            return false;
        };
        self.undo_stack.push(self.snapshot());
        self.text = next.text;
        self.selected_range = next.selected_range;
        self.selection_reversed = next.selection_reversed;
        self.marked_range = None;
        cx.emit(EditableTextEvent::Changed);
        cx.notify();
        true
    }

    fn snapshot(&self) -> EditSnapshot {
        EditSnapshot {
            text: self.text.clone(),
            selected_range: self.selected_range.clone(),
            selection_reversed: self.selection_reversed,
        }
    }

    fn push_undo_snapshot(&mut self) {
        if self.undo_stack.len() >= MAX_UNDO_HISTORY {
            self.undo_stack.remove(0);
        }
        self.undo_stack.push(self.snapshot());
        self.redo_stack.clear();
    }

    fn clamp_to_char_boundary(&self, offset: usize) -> usize {
        let mut clamped = offset.min(self.text.len());
        while clamped > 0 && !self.text.is_char_boundary(clamped) {
            clamped -= 1;
        }
        clamped
    }

    fn move_to(&mut self, offset: usize, cx: &mut Context<Self>) {
        let offset = self.clamp_to_char_boundary(offset);
        self.selected_range = offset..offset;
        self.selection_reversed = false;
        cx.notify();
    }

    fn select_to(&mut self, offset: usize, cx: &mut Context<Self>) {
        let offset = self.clamp_to_char_boundary(offset);
        if self.selection_reversed {
            self.selected_range.start = offset;
        } else {
            self.selected_range.end = offset;
        }
        if self.selected_range.end < self.selected_range.start {
            self.selection_reversed = !self.selection_reversed;
            self.selected_range = self.selected_range.end..self.selected_range.start;
        }
        cx.notify();
    }

    /// Returns the previous UAX #29 grapheme cluster boundary before `offset`.
    pub fn previous_grapheme_boundary(&self, offset: usize) -> usize {
        let offset = self.clamp_to_char_boundary(offset);
        self.text[..offset]
            .grapheme_indices(true)
            .next_back()
            .map(|(ix, _)| ix)
            .unwrap_or(0)
    }

    /// Returns the next UAX #29 grapheme cluster boundary after `offset`.
    pub fn next_grapheme_boundary(&self, offset: usize) -> usize {
        let offset = self.clamp_to_char_boundary(offset);
        self.text[offset..]
            .grapheme_indices(true)
            .nth(1)
            .map(|(ix, _)| offset + ix)
            .unwrap_or(self.text.len())
    }

    /// Returns the previous UAX #29 word boundary before `offset`.
    pub fn previous_word_boundary(&self, offset: usize) -> usize {
        let offset = self.clamp_to_char_boundary(offset);
        self.text[..offset]
            .split_word_bound_indices()
            .rfind(|(_, segment)| !segment.chars().all(char::is_whitespace))
            .map(|(ix, _)| ix)
            .unwrap_or(0)
    }

    /// Returns the next UAX #29 word boundary after `offset`.
    pub fn next_word_boundary(&self, offset: usize) -> usize {
        let offset = self.clamp_to_char_boundary(offset);
        let mut iter = self.text[offset..].split_word_bound_indices();
        while let Some((ix, segment)) = iter.next() {
            if ix == 0 && segment.chars().all(char::is_whitespace) {
                continue;
            }
            if !segment.chars().all(char::is_whitespace) {
                return offset + ix + segment.len();
            }
        }
        self.text.len()
    }

    fn word_range_at(&self, offset: usize) -> Range<usize> {
        let offset = self.clamp_to_char_boundary(offset);
        for (ix, segment) in self.text.split_word_bound_indices() {
            let end = ix + segment.len();
            if offset >= ix && offset <= end && !segment.is_empty() {
                if offset == end && end < self.text.len() {
                    continue;
                }
                return ix..end;
            }
        }
        offset..offset
    }

    fn line_range_at(&self, offset: usize) -> Range<usize> {
        let offset = self.clamp_to_char_boundary(offset);
        let start = self.text[..offset]
            .rfind('\n')
            .map(|ix| ix + 1)
            .unwrap_or(0);
        let end = self.text[offset..]
            .find('\n')
            .map(|ix| offset + ix)
            .unwrap_or(self.text.len());
        start..end
    }

    fn offset_from_utf16(&self, offset_utf16: usize) -> usize {
        let mut utf8_offset = 0;
        let mut utf16_count = 0;
        for ch in self.text.chars() {
            if utf16_count >= offset_utf16 {
                break;
            }
            utf16_count += ch.len_utf16();
            utf8_offset += ch.len_utf8();
        }
        utf8_offset
    }

    fn offset_to_utf16(&self, offset_utf8: usize) -> usize {
        let offset_utf8 = self.clamp_to_char_boundary(offset_utf8);
        self.text[..offset_utf8].chars().map(char::len_utf16).sum()
    }

    fn range_to_utf16(&self, range: &Range<usize>) -> Range<usize> {
        self.offset_to_utf16(range.start)..self.offset_to_utf16(range.end)
    }

    fn range_from_utf16(&self, range_utf16: &Range<usize>) -> Range<usize> {
        self.offset_from_utf16(range_utf16.start)..self.offset_from_utf16(range_utf16.end)
    }

    fn display_text(&self) -> String {
        if let Some(mask) = self.mask_char {
            self.text
                .chars()
                .map(|ch| if ch == '\n' { '\n' } else { mask })
                .collect()
        } else {
            self.text.clone()
        }
    }

    fn logical_to_display_offset(&self, logical_offset: usize) -> usize {
        let logical_offset = self.clamp_to_char_boundary(logical_offset);
        let Some(mask) = self.mask_char else {
            return logical_offset;
        };
        let mask_len = mask.len_utf8();
        self.text[..logical_offset]
            .chars()
            .map(|ch| if ch == '\n' { 1 } else { mask_len })
            .sum()
    }

    fn display_to_logical_offset(&self, display_offset: usize) -> usize {
        let Some(mask) = self.mask_char else {
            return self.clamp_to_char_boundary(display_offset);
        };
        let mask_len = mask.len_utf8();
        let mut seen_display = 0;
        for (byte_ix, ch) in self.text.char_indices() {
            if seen_display >= display_offset {
                return byte_ix;
            }
            seen_display += if ch == '\n' { 1 } else { mask_len };
        }
        self.text.len()
    }

    fn index_for_mouse_position(&self, position: Point<Pixels>) -> usize {
        let Some(layout) = self.last_layout.as_ref() else {
            return self.text.len();
        };
        if self.text.is_empty() || layout.lines.is_empty() {
            return 0;
        }
        let y_offset = single_line_vertical_offset(
            self.multi_line,
            layout.bounds.size.height,
            layout.line_height,
        );
        let local = point(
            position.x - layout.bounds.origin.x + self.scroll_offset.x,
            position.y - layout.bounds.origin.y - y_offset + self.scroll_offset.y,
        );
        if self.multi_line && local.y < px(0.) {
            return 0;
        }

        let mut y_cursor = px(0.);
        for (line_ix, wrapped_line) in layout.lines.iter().enumerate() {
            let visual_rows = wrapped_line.wrap_boundaries.len() + 1;
            let block_height = layout.line_height * visual_rows as f32;
            let is_last = line_ix + 1 == layout.lines.len();
            if local.y < y_cursor + block_height || is_last {
                let rel_y =
                    (local.y - y_cursor).clamp(px(0.), (block_height - px(0.5)).max(px(0.)));
                let local_in_line = point(local.x, rel_y);
                let idx_in_line = match wrapped_line
                    .closest_index_for_position(local_in_line, layout.line_height)
                {
                    Ok(ix) | Err(ix) => ix,
                };
                let display_offset = layout.line_byte_starts[line_ix] + idx_in_line;
                return self.display_to_logical_offset(display_offset);
            }
            y_cursor += block_height;
        }

        self.text.len()
    }

    fn position_for_logical_offset(
        &self,
        logical_offset: usize,
    ) -> Option<(Point<Pixels>, Pixels)> {
        let layout = self.last_layout.as_ref()?;
        let y_offset = single_line_vertical_offset(
            self.multi_line,
            layout.bounds.size.height,
            layout.line_height,
        );
        if layout.lines.is_empty() {
            return Some((point(px(0.), y_offset), layout.line_height));
        }
        let display_offset = self
            .logical_to_display_offset(logical_offset)
            .min(layout.display_len);

        let mut y_cursor = y_offset;
        for (line_ix, wrapped_line) in layout.lines.iter().enumerate() {
            let line_start = layout.line_byte_starts[line_ix];
            let line_end = line_start + wrapped_line.len();
            let is_last = line_ix + 1 == layout.lines.len();
            if display_offset <= line_end || is_last {
                let local_idx = display_offset
                    .saturating_sub(line_start)
                    .min(wrapped_line.len());
                let pos = wrapped_line
                    .position_for_index(local_idx, layout.line_height)
                    .unwrap_or_default();
                return Some((point(pos.x, y_cursor + pos.y), layout.line_height));
            }
            let visual_rows = wrapped_line.wrap_boundaries.len() + 1;
            y_cursor += layout.line_height * visual_rows as f32;
        }

        Some((point(px(0.), y_offset), layout.line_height))
    }

    fn ensure_caret_visible(&mut self, bounds: Bounds<Pixels>) {
        let Some((caret_pos, line_height)) = self.position_for_logical_offset(self.cursor_offset())
        else {
            return;
        };
        let viewport = bounds.size;
        if viewport.width <= px(0.) || viewport.height <= px(0.) {
            return;
        }

        if !self.multi_line {
            let margin = px(4.);
            if caret_pos.x < self.scroll_offset.x {
                self.scroll_offset.x = (caret_pos.x - margin).max(px(0.));
            } else if caret_pos.x + margin > self.scroll_offset.x + viewport.width {
                self.scroll_offset.x = (caret_pos.x + margin - viewport.width).max(px(0.));
            }
            self.scroll_offset.y = px(0.);
        } else {
            self.scroll_offset.x = px(0.);
            if caret_pos.y < self.scroll_offset.y {
                self.scroll_offset.y = caret_pos.y.max(px(0.));
            } else if caret_pos.y + line_height > self.scroll_offset.y + viewport.height {
                self.scroll_offset.y = (caret_pos.y + line_height - viewport.height).max(px(0.));
            }
        }
    }

    fn move_vertical(&mut self, delta_rows: f32, extend_selection: bool, cx: &mut Context<Self>) {
        let Some((caret_pos, line_height)) = self.position_for_logical_offset(self.cursor_offset())
        else {
            return;
        };
        let Some(layout) = self.last_layout.as_ref() else {
            return;
        };
        let target_screen = point(
            layout.bounds.origin.x + caret_pos.x - self.scroll_offset.x,
            layout.bounds.origin.y + caret_pos.y + line_height * delta_rows + line_height * 0.5
                - self.scroll_offset.y,
        );
        let next_offset = self.index_for_mouse_position(target_screen);
        if extend_selection {
            self.select_to(next_offset, cx);
        } else {
            self.move_to(next_offset, cx);
        }
    }

    fn handle_key_down(
        &mut self,
        event: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.disabled {
            return;
        }
        let key = event.keystroke.key.as_str();
        let mods = event.keystroke.modifiers;
        let primary = mods.platform || mods.control;

        if primary {
            match key {
                "a" => {
                    self.select_all(cx);
                    cx.stop_propagation();
                    return;
                }
                "c" => {
                    if !self.selected_range.is_empty() && self.mask_char.is_none() {
                        cx.write_to_clipboard(ClipboardItem::new_string(
                            self.text[self.selected_range.clone()].to_string(),
                        ));
                    }
                    cx.stop_propagation();
                    return;
                }
                "x" => {
                    if !self.read_only && !self.selected_range.is_empty() {
                        if self.mask_char.is_none() {
                            cx.write_to_clipboard(ClipboardItem::new_string(
                                self.text[self.selected_range.clone()].to_string(),
                            ));
                        }
                        self.replace_text_in_range(None, "", window, cx);
                    }
                    cx.stop_propagation();
                    return;
                }
                "v" => {
                    if !self.read_only
                        && let Some(text) = cx.read_from_clipboard().and_then(|item| item.text())
                    {
                        self.replace_text_in_range(None, &text, window, cx);
                    }
                    cx.stop_propagation();
                    return;
                }
                "z" => {
                    if mods.shift {
                        self.redo(cx);
                    } else {
                        self.undo(cx);
                    }
                    cx.stop_propagation();
                    return;
                }
                "left" => {
                    let target = self.line_range_at(self.cursor_offset()).start;
                    if mods.shift {
                        self.select_to(target, cx);
                    } else {
                        self.move_to(target, cx);
                    }
                    cx.stop_propagation();
                    return;
                }
                "right" => {
                    let target = self.line_range_at(self.cursor_offset()).end;
                    if mods.shift {
                        self.select_to(target, cx);
                    } else {
                        self.move_to(target, cx);
                    }
                    cx.stop_propagation();
                    return;
                }
                "up" => {
                    if mods.shift {
                        self.select_to(0, cx);
                    } else {
                        self.move_to(0, cx);
                    }
                    cx.stop_propagation();
                    return;
                }
                "down" => {
                    let end = self.text.len();
                    if mods.shift {
                        self.select_to(end, cx);
                    } else {
                        self.move_to(end, cx);
                    }
                    cx.stop_propagation();
                    return;
                }
                "enter" => {
                    cx.emit(EditableTextEvent::Submitted);
                    cx.stop_propagation();
                    return;
                }
                _ => {}
            }
        }

        match key {
            "left" => {
                let target = if mods.alt {
                    self.previous_word_boundary(self.cursor_offset())
                } else if !mods.shift && !self.selected_range.is_empty() {
                    self.selected_range.start
                } else {
                    self.previous_grapheme_boundary(self.cursor_offset())
                };
                if mods.shift {
                    self.select_to(target, cx);
                } else {
                    self.move_to(target, cx);
                }
                cx.stop_propagation();
            }
            "right" => {
                let target = if mods.alt {
                    self.next_word_boundary(self.cursor_offset())
                } else if !mods.shift && !self.selected_range.is_empty() {
                    self.selected_range.end
                } else {
                    self.next_grapheme_boundary(self.cursor_offset())
                };
                if mods.shift {
                    self.select_to(target, cx);
                } else {
                    self.move_to(target, cx);
                }
                cx.stop_propagation();
            }
            "up" if self.multi_line => {
                self.move_vertical(-1.0, mods.shift, cx);
                cx.stop_propagation();
            }
            "down" if self.multi_line => {
                self.move_vertical(1.0, mods.shift, cx);
                cx.stop_propagation();
            }
            "home" => {
                let target = if self.multi_line {
                    self.line_range_at(self.cursor_offset()).start
                } else {
                    0
                };
                if mods.shift {
                    self.select_to(target, cx);
                } else {
                    self.move_to(target, cx);
                }
                cx.stop_propagation();
            }
            "end" => {
                let target = if self.multi_line {
                    self.line_range_at(self.cursor_offset()).end
                } else {
                    self.text.len()
                };
                if mods.shift {
                    self.select_to(target, cx);
                } else {
                    self.move_to(target, cx);
                }
                cx.stop_propagation();
            }
            "backspace" if !self.read_only => {
                if self.selected_range.is_empty() {
                    let target = if mods.alt {
                        self.previous_word_boundary(self.cursor_offset())
                    } else {
                        self.previous_grapheme_boundary(self.cursor_offset())
                    };
                    self.select_to(target, cx);
                }
                self.replace_text_in_range(None, "", window, cx);
                cx.stop_propagation();
            }
            "delete" if !self.read_only => {
                if self.selected_range.is_empty() {
                    let target = if mods.alt {
                        self.next_word_boundary(self.cursor_offset())
                    } else {
                        self.next_grapheme_boundary(self.cursor_offset())
                    };
                    self.select_to(target, cx);
                }
                self.replace_text_in_range(None, "", window, cx);
                cx.stop_propagation();
            }
            "enter" => {
                if self.multi_line && !self.read_only {
                    self.replace_text_in_range(None, "\n", window, cx);
                } else {
                    cx.emit(EditableTextEvent::Submitted);
                }
                cx.stop_propagation();
            }
            _ => {}
        }
    }

    fn handle_mouse_down(
        &mut self,
        event: &MouseDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.disabled || event.button != MouseButton::Left {
            return;
        }
        window.focus(&self.focus_handle);
        self.is_selecting = true;
        let offset = self.index_for_mouse_position(event.position);
        match event.click_count {
            2 => {
                let range = self.word_range_at(offset);
                self.selected_range = range;
                self.selection_reversed = false;
                cx.notify();
            }
            count if count >= 3 => {
                let range = self.line_range_at(offset);
                self.selected_range = range;
                self.selection_reversed = false;
                cx.notify();
            }
            _ => {
                if event.modifiers.shift {
                    self.select_to(offset, cx);
                } else {
                    self.move_to(offset, cx);
                }
            }
        }
    }

    fn handle_mouse_move(&mut self, event: &MouseMoveEvent, cx: &mut Context<Self>) {
        if self.is_selecting && event.dragging() {
            let offset = self.index_for_mouse_position(event.position);
            self.select_to(offset, cx);
        }
    }

    fn handle_mouse_up(&mut self, _event: &MouseUpEvent) {
        self.is_selecting = false;
    }
}

impl EntityInputHandler for EditableTextState {
    fn text_for_range(
        &mut self,
        range_utf16: Range<usize>,
        adjusted_range: &mut Option<Range<usize>>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<String> {
        let range = self.range_from_utf16(&range_utf16);
        adjusted_range.replace(self.range_to_utf16(&range));
        Some(self.text[range].to_string())
    }

    fn selected_text_range(
        &mut self,
        _ignore_disabled_input: bool,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<UTF16Selection> {
        Some(UTF16Selection {
            range: self.range_to_utf16(&self.selected_range),
            reversed: self.selection_reversed,
        })
    }

    fn marked_text_range(
        &self,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<Range<usize>> {
        self.marked_range
            .as_ref()
            .map(|range| self.range_to_utf16(range))
    }

    fn unmark_text(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        self.marked_range = None;
        cx.notify();
    }

    fn replace_text_in_range(
        &mut self,
        range_utf16: Option<Range<usize>>,
        new_text: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.disabled || self.read_only {
            return;
        }
        let range = range_utf16
            .as_ref()
            .map(|range_utf16| self.range_from_utf16(range_utf16))
            .or_else(|| self.marked_range.clone())
            .unwrap_or_else(|| self.selected_range.clone());

        let sanitized = if self.multi_line {
            new_text.replace("\r\n", "\n").replace('\r', "\n")
        } else {
            sanitize_single_line(new_text)
        };

        self.push_undo_snapshot();
        self.text.replace_range(range.clone(), &sanitized);
        let new_caret = range.start + sanitized.len();
        self.selected_range = new_caret..new_caret;
        self.selection_reversed = false;
        self.marked_range = None;
        window.invalidate_character_coordinates();
        cx.emit(EditableTextEvent::Changed);
        cx.notify();
    }

    fn replace_and_mark_text_in_range(
        &mut self,
        range_utf16: Option<Range<usize>>,
        new_text: &str,
        new_selected_range_utf16: Option<Range<usize>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.disabled || self.read_only {
            return;
        }
        let range = range_utf16
            .as_ref()
            .map(|range_utf16| self.range_from_utf16(range_utf16))
            .or_else(|| self.marked_range.clone())
            .unwrap_or_else(|| self.selected_range.clone());

        let sanitized = if self.multi_line {
            new_text.replace("\r\n", "\n").replace('\r', "\n")
        } else {
            sanitize_single_line(new_text)
        };

        self.text.replace_range(range.clone(), &sanitized);
        if !sanitized.is_empty() {
            self.marked_range = Some(range.start..range.start + sanitized.len());
        } else {
            self.marked_range = None;
        }
        self.selected_range = new_selected_range_utf16
            .as_ref()
            .map(|sel| self.range_from_utf16(sel))
            .map(|sel| sel.start + range.start..sel.end + range.start)
            .unwrap_or_else(|| range.start + sanitized.len()..range.start + sanitized.len());
        self.selection_reversed = false;
        window.invalidate_character_coordinates();
        cx.notify();
    }

    fn bounds_for_range(
        &mut self,
        range_utf16: Range<usize>,
        element_bounds: Bounds<Pixels>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<Bounds<Pixels>> {
        let range = self.range_from_utf16(&range_utf16);
        let (start_pos, line_height) = self.position_for_logical_offset(range.start)?;
        let (end_pos, _) = self.position_for_logical_offset(range.end)?;
        let origin = point(
            element_bounds.origin.x + start_pos.x - self.scroll_offset.x,
            element_bounds.origin.y + start_pos.y - self.scroll_offset.y,
        );
        let width = if (end_pos.y - start_pos.y).abs() < px(0.5) {
            (end_pos.x - start_pos.x).max(px(1.))
        } else {
            (element_bounds.size.width - start_pos.x).max(px(1.))
        };
        let height = ((end_pos.y - start_pos.y) + line_height).max(line_height);
        Some(Bounds::new(origin, size(width, height)))
    }

    fn character_index_for_point(
        &mut self,
        point: Point<Pixels>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<usize> {
        let logical = self.index_for_mouse_position(point);
        Some(self.offset_to_utf16(logical))
    }

    fn accepts_text_input(&self, _window: &mut Window, _cx: &mut Context<Self>) -> bool {
        !self.disabled && !self.read_only
    }
}

fn sanitize_single_line(text: &str) -> String {
    text.replace(['\r', '\n'], " ")
}

fn single_line_vertical_offset(
    multi_line: bool,
    bounds_height: Pixels,
    line_height: Pixels,
) -> Pixels {
    if multi_line {
        px(0.)
    } else {
        ((bounds_height - line_height) * 0.5).max(px(0.))
    }
}

/// Constructs a headless [`EditableText`] element bound to `state`.
pub fn editable_text(id: impl Into<ElementId>, state: Entity<EditableTextState>) -> EditableText {
    EditableText {
        id: id.into(),
        state,
        style: StyleRefinement::default(),
        selection_color: hsla(0.58, 0.8, 0.55, 0.30),
        caret_color: None,
        placeholder_color: None,
        caret_width: px(1.5),
    }
}

/// Convenience alias for a single-line [`EditableText`] element.
pub fn text_input(id: impl Into<ElementId>, state: Entity<EditableTextState>) -> EditableText {
    editable_text(id, state)
}

/// Convenience alias for a multi-line [`EditableText`] element.
pub fn text_area(id: impl Into<ElementId>, state: Entity<EditableTextState>) -> EditableText {
    editable_text(id, state)
}

/// Headless editable text element supporting single-line and multi-line editing,
/// IME, mouse/keyboard selection, AccessKit, and deterministic testing hooks.
pub struct EditableText {
    id: ElementId,
    state: Entity<EditableTextState>,
    style: StyleRefinement,
    selection_color: Hsla,
    caret_color: Option<Hsla>,
    placeholder_color: Option<Hsla>,
    caret_width: Pixels,
}

impl EditableText {
    /// Sets the highlight fill color used for selected text ranges.
    pub fn selection_color(mut self, color: impl Into<Hsla>) -> Self {
        self.selection_color = color.into();
        self
    }

    /// Sets the caret color (defaults to the resolved text color).
    pub fn caret_color(mut self, color: impl Into<Hsla>) -> Self {
        self.caret_color = Some(color.into());
        self
    }

    /// Sets the placeholder text color (defaults to text color at 50% alpha).
    pub fn placeholder_color(mut self, color: impl Into<Hsla>) -> Self {
        self.placeholder_color = Some(color.into());
        self
    }

    /// Sets the caret stroke width (defaults to `1.5px`).
    pub fn caret_width(mut self, width: Pixels) -> Self {
        self.caret_width = width;
        self
    }
}

impl Styled for EditableText {
    fn style(&mut self) -> &mut StyleRefinement {
        &mut self.style
    }
}

impl IntoElement for EditableText {
    type Element = Self;

    fn into_element(self) -> Self::Element {
        self
    }
}

#[doc(hidden)]
pub struct EditableTextPrepaintState {
    hitbox: Hitbox,
    lines: SmallVec<[WrappedLine; 1]>,
    line_byte_starts: SmallVec<[usize; 4]>,
    line_height: Pixels,
    is_placeholder: bool,
    display_len: usize,
    text_color: Hsla,
}

impl Element for EditableText {
    type RequestLayoutState = Style;
    type PrepaintState = EditableTextPrepaintState;

    fn id(&self) -> Option<ElementId> {
        Some(self.id.clone())
    }

    fn source_location(&self) -> Option<&'static core::panic::Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, Self::RequestLayoutState) {
        let mut style = Style::default();
        style.refine(&self.style);
        let mut text_style = window.text_style();
        text_style.refine(&style.text);
        let line_height = text_style.line_height_in_pixels(window.rem_size());
        if style.min_size.height == Length::Auto {
            style.min_size.height = line_height.into();
        }
        let layout_id = window.request_layout(style.clone(), [], cx);
        (layout_id, style)
    }

    fn prepaint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        style: &mut Style,
        window: &mut Window,
        cx: &mut App,
    ) -> Self::PrepaintState {
        let hitbox = window.insert_hitbox(bounds, HitboxBehavior::Normal);

        let (focus_handle, display_text, placeholder, multi_line, marked_range) = {
            let state = self.state.read(cx);
            (
                state.focus_handle.clone(),
                state.display_text(),
                state.placeholder.clone(),
                state.multi_line,
                state.marked_range.clone(),
            )
        };
        // Связываем focus_handle с собственным dispatch-узлом элемента, чтобы
        // `window.on_key_event` в `paint` получал клавиатурные события фокуса.
        window.set_focus_handle(&focus_handle, cx);

        let mut text_style = window.text_style();
        text_style.refine(&style.text);
        let font_size = text_style.font_size.to_pixels(window.rem_size());
        let line_height = text_style.line_height_in_pixels(window.rem_size());
        let text_color = text_style.color;

        let is_placeholder = display_text.is_empty() && !placeholder.is_empty();
        let (shown_text, shown_color) = if is_placeholder {
            let placeholder_color = self.placeholder_color.unwrap_or_else(|| {
                let mut color = text_color;
                color.a *= 0.5;
                color
            });
            (placeholder.to_string(), placeholder_color)
        } else {
            (display_text, text_color)
        };

        let mut runs = Vec::new();
        if is_placeholder || marked_range.is_none() {
            if !shown_text.is_empty() {
                runs.push(TextRun {
                    len: shown_text.len(),
                    font: text_style.font(),
                    color: shown_color,
                    background_color: None,
                    underline: None,
                    strikethrough: None,
                    letter_spacing: text_style.letter_spacing,
                });
            }
        } else if let Some(marked) = marked_range {
            let state = self.state.read(cx);
            let m_start = state
                .logical_to_display_offset(marked.start)
                .min(shown_text.len());
            let m_end = state
                .logical_to_display_offset(marked.end)
                .clamp(m_start, shown_text.len());
            if m_start > 0 {
                runs.push(TextRun {
                    len: m_start,
                    font: text_style.font(),
                    color: shown_color,
                    background_color: None,
                    underline: None,
                    strikethrough: None,
                    letter_spacing: text_style.letter_spacing,
                });
            }
            if m_end > m_start {
                runs.push(TextRun {
                    len: m_end - m_start,
                    font: text_style.font(),
                    color: shown_color,
                    background_color: None,
                    underline: Some(UnderlineStyle {
                        thickness: px(1.),
                        color: Some(shown_color),
                        wavy: false,
                    }),
                    strikethrough: None,
                    letter_spacing: text_style.letter_spacing,
                });
            }
            if m_end < shown_text.len() {
                runs.push(TextRun {
                    len: shown_text.len() - m_end,
                    font: text_style.font(),
                    color: shown_color,
                    background_color: None,
                    underline: None,
                    strikethrough: None,
                    letter_spacing: text_style.letter_spacing,
                });
            }
        }

        let wrap_width = if multi_line && bounds.size.width > px(0.) {
            Some(bounds.size.width)
        } else {
            None
        };

        let mut line_byte_starts = SmallVec::new();
        line_byte_starts.push(0);
        for (ix, ch) in shown_text.char_indices() {
            if ch == '\n' {
                line_byte_starts.push(ix + 1);
            }
        }

        let lines = if shown_text.is_empty() {
            SmallVec::new()
        } else {
            window
                .text_system()
                .shape_text(
                    SharedString::from(shown_text.clone()),
                    font_size,
                    &runs,
                    wrap_width,
                    None,
                )
                .unwrap_or_default()
        };

        let display_len = shown_text.len();
        self.state.update(cx, |state, _| {
            state.last_layout = Some(CachedTextLayout {
                lines: lines.clone(),
                line_byte_starts: line_byte_starts.clone(),
                line_height,
                bounds,
                display_len: if is_placeholder { 0 } else { display_len },
            });
            state.ensure_caret_visible(bounds);
        });

        EditableTextPrepaintState {
            hitbox,
            lines,
            line_byte_starts,
            line_height,
            is_placeholder,
            display_len,
            text_color,
        }
    }

    fn paint(
        &mut self,
        global_id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        style: &mut Style,
        prepaint: &mut Self::PrepaintState,
        window: &mut Window,
        cx: &mut App,
    ) {
        let (focus_handle, disabled, read_only, multi_line, placeholder, mask_char, raw_value) = {
            let state = self.state.read(cx);
            (
                state.focus_handle.clone(),
                state.disabled,
                state.read_only,
                state.multi_line,
                state.placeholder.clone(),
                state.mask_char,
                state.text.clone(),
            )
        };

        if !disabled {
            window.set_cursor_style(CursorStyle::IBeam, &prepaint.hitbox);
        }

        // Регистрируем AccessKit-узел с поддержкой `Action::Focus` и `Action::SetValue`.
        let semantic =
            if window.should_build_accessibility_tree() && style.display != crate::Display::None {
                let role = if multi_line {
                    accesskit::Role::MultilineTextInput
                } else {
                    accesskit::Role::TextInput
                };
                let mut node = accesskit::Node::new(role);
                if mask_char.is_none() {
                    node.set_value(raw_value);
                }
                if !placeholder.is_empty() {
                    node.set_placeholder(placeholder.to_string());
                }
                if read_only {
                    node.set_read_only();
                }
                if disabled {
                    node.set_disabled();
                } else {
                    node.add_action(accesskit::Action::Focus);
                    if !read_only {
                        node.add_action(accesskit::Action::SetValue);
                    }
                }
                let action_handler: Option<crate::accessibility::ActionCallback> =
                    if !disabled && !read_only {
                        let state = self.state.clone();
                        Some(std::rc::Rc::new(move |request, _window, cx| {
                            if request.action == accesskit::Action::SetValue
                                && let Some(accesskit::ActionData::Value(value)) = &request.data
                            {
                                state.update(cx, |state, cx| {
                                    state.set_text(value.as_ref(), cx);
                                });
                            }
                        }))
                    } else {
                        None
                    };
                #[cfg(feature = "testing-hooks")]
                let testing_bounds_info = crate::window::testing_compute_node_bounds(
                    &window.content_mask(),
                    bounds,
                    window.element_transform(),
                    window.scale_factor(),
                );
                window.begin_semantic_element(
                    global_id,
                    node,
                    bounds,
                    Some(focus_handle.clone()),
                    action_handler,
                    #[cfg(feature = "testing-hooks")]
                    crate::accessibility::TestingSemanticMeta {
                        selector: None,
                        hitbox_id: Some(prepaint.hitbox.id),
                        bounds: testing_bounds_info.0,
                        raw_bounds: testing_bounds_info.1,
                        clipped: testing_bounds_info.2,
                    },
                );
                true
            } else {
                false
            };

        window.handle_input(
            &focus_handle,
            ElementInputHandler::new(bounds, self.state.clone()),
            cx,
        );

        let state_for_key = self.state.clone();
        let focus_for_key = focus_handle.clone();
        window.on_key_event(move |event: &KeyDownEvent, phase, window, cx| {
            if phase == crate::DispatchPhase::Bubble && focus_for_key.is_focused(window) {
                state_for_key.update(cx, |state, cx| {
                    state.handle_key_down(event, window, cx);
                });
            }
        });

        let state_for_down = self.state.clone();
        let hitbox_for_down = prepaint.hitbox.clone();
        window.on_mouse_event(move |event: &MouseDownEvent, phase, window, cx| {
            if phase == crate::DispatchPhase::Bubble && hitbox_for_down.is_hovered(window) {
                state_for_down.update(cx, |state, cx| {
                    state.handle_mouse_down(event, window, cx);
                });
            }
        });

        let state_for_move = self.state.clone();
        window.on_mouse_event(move |event: &MouseMoveEvent, phase, _window, cx| {
            if phase == crate::DispatchPhase::Bubble {
                state_for_move.update(cx, |state, cx| {
                    state.handle_mouse_move(event, cx);
                });
            }
        });

        let state_for_up = self.state.clone();
        window.on_mouse_event(move |event: &MouseUpEvent, phase, _window, cx| {
            if phase == crate::DispatchPhase::Bubble {
                state_for_up.update(cx, |state, _| {
                    state.handle_mouse_up(event);
                });
            }
        });

        let is_focused = focus_handle.is_focused(window);
        let selection_color = self.selection_color;
        let caret_color = self.caret_color.unwrap_or(prepaint.text_color);
        let caret_width = self.caret_width;
        let scroll_offset = self.state.read(cx).scroll_offset;
        let selected_range = self.state.read(cx).selected_range.clone();
        let cursor_offset = self.state.read(cx).cursor_offset();
        let selection_quads =
            if is_focused && !selected_range.is_empty() && !prepaint.is_placeholder {
                compute_selection_quads(
                    self.state.read(cx),
                    &selected_range,
                    bounds,
                    scroll_offset,
                    prepaint.line_height,
                    selection_color,
                )
            } else {
                Vec::new()
            };

        let caret_quad = if is_focused && selected_range.is_empty() && !disabled && !read_only {
            self.state
                .read(cx)
                .position_for_logical_offset(cursor_offset)
                .map(|(pos, line_height)| {
                    fill(
                        Bounds::new(
                            point(
                                bounds.origin.x + pos.x - scroll_offset.x,
                                bounds.origin.y + pos.y - scroll_offset.y,
                            ),
                            size(caret_width, line_height),
                        ),
                        caret_color,
                    )
                })
        } else {
            None
        };

        let content_mask = ContentMask { bounds };
        style.paint(bounds, window, cx, |window, cx| {
            window.with_content_mask(Some(content_mask), |window| {
                for selection_quad in selection_quads {
                    window.paint_quad(selection_quad);
                }

                let mut y_cursor = single_line_vertical_offset(
                    multi_line,
                    bounds.size.height,
                    prepaint.line_height,
                );
                for wrapped_line in &prepaint.lines {
                    let origin = point(
                        bounds.origin.x - scroll_offset.x,
                        bounds.origin.y + y_cursor - scroll_offset.y,
                    );
                    let _ = wrapped_line.paint(
                        origin,
                        prepaint.line_height,
                        TextAlign::Left,
                        None,
                        window,
                        cx,
                    );
                    let visual_rows = wrapped_line.wrap_boundaries.len() + 1;
                    y_cursor += prepaint.line_height * visual_rows as f32;
                }

                if let Some(caret) = caret_quad {
                    window.paint_quad(caret);
                }
            });
        });

        if semantic {
            window
                .next_frame
                .semantic_paint
                .push(crate::accessibility::SemanticPaint::Exit);
        }

        let _ = (&prepaint.line_byte_starts, prepaint.display_len);
    }
}

fn compute_selection_quads(
    state: &EditableTextState,
    selected_range: &Range<usize>,
    bounds: Bounds<Pixels>,
    scroll_offset: Point<Pixels>,
    line_height: Pixels,
    color: Hsla,
) -> Vec<crate::PaintQuad> {
    let Some((start_pos, _)) = state.position_for_logical_offset(selected_range.start) else {
        return Vec::new();
    };
    let Some((end_pos, _)) = state.position_for_logical_offset(selected_range.end) else {
        return Vec::new();
    };

    if (end_pos.y - start_pos.y).abs() < px(0.5) {
        let width = (end_pos.x - start_pos.x).max(px(2.));
        return vec![fill(
            Bounds::new(
                point(
                    bounds.origin.x + start_pos.x - scroll_offset.x,
                    bounds.origin.y + start_pos.y - scroll_offset.y,
                ),
                size(width, line_height),
            ),
            color,
        )];
    }

    let mut quads = Vec::new();
    // Первая строка выделения (от start_pos.x до правого края).
    quads.push(fill(
        Bounds::new(
            point(
                bounds.origin.x + start_pos.x - scroll_offset.x,
                bounds.origin.y + start_pos.y - scroll_offset.y,
            ),
            size((bounds.size.width - start_pos.x).max(px(4.)), line_height),
        ),
        color,
    ));

    // Промежуточные полные строки.
    let mut row_y = start_pos.y + line_height;
    while row_y + px(0.5) < end_pos.y {
        quads.push(fill(
            Bounds::new(
                point(
                    bounds.origin.x - scroll_offset.x,
                    bounds.origin.y + row_y - scroll_offset.y,
                ),
                size(bounds.size.width, line_height),
            ),
            color,
        ));
        row_y += line_height;
    }

    // Последняя строка выделения (от 0 до end_pos.x).
    if end_pos.x > px(0.) {
        quads.push(fill(
            Bounds::new(
                point(
                    bounds.origin.x - scroll_offset.x,
                    bounds.origin.y + end_pos.y - scroll_offset.y,
                ),
                size(end_pos.x, line_height),
            ),
            color,
        ));
    }

    quads
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{AppContext, ParentElement, Render, TestAppContext, VisualTestContext, div};

    struct EditableTestView {
        state: Entity<EditableTextState>,
    }

    impl Render for EditableTestView {
        fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
            div().size(px(300.)).child(
                text_input("test-input", self.state.clone())
                    .w(px(240.))
                    .h(px(28.)),
            )
        }
    }

    #[crate::test]
    fn editable_text_utf16_ime_word_boundaries_undo_and_bounds(cx: &mut TestAppContext) {
        let state = cx.new(|cx| EditableTextState::single_line(cx));
        let state_clone = state.clone();
        let window = cx.add_window(move |_, _| EditableTestView { state: state_clone });
        let mut cx = VisualTestContext::from_window(window.into(), cx);
        cx.run_until_parked();

        // Кириллица + суррогатная пара эмодзи (UTF-16 длина 2) + IME marked text.
        state.update(&mut cx, |input, cx| {
            input.set_text("Привет 🎉 мир", cx);
        });
        cx.run_until_parked();

        cx.update(|window, cx| {
            state.update(cx, |input, cx| {
                // Проверка UTF-16 преобразования через эмодзи.
                let utf16_len = input.offset_to_utf16(input.text().len());
                // "Привет " (7) + "🎉" (2 UTF-16) + " мир" (4) = 13 UTF-16 code units.
                assert_eq!(utf16_len, 13);
                assert_eq!(input.offset_from_utf16(13), input.text().len());

                // UAX #29 границы слов.
                let prev_word = input.previous_word_boundary(input.text().len());
                assert_eq!(&input.text()[prev_word..], "мир");

                // IME marked text + commit + undo/redo.
                input.set_selected_range(input.text().len()..input.text().len(), cx);
                input.replace_and_mark_text_in_range(None, "!", None, window, cx);
                assert!(input.marked_text_range(window, cx).is_some());
                input.replace_text_in_range(None, "!", window, cx);
                assert!(input.marked_text_range(window, cx).is_none());
                assert_eq!(input.text(), "Привет 🎉 мир!");

                assert!(input.undo(cx));
                assert_eq!(input.text(), "Привет 🎉 мир!");
                // Undo после replace_and_mark -> snapshot был сделан до replace_text_in_range;
                // проверим явный edit + undo/redo.
                input.replace_text_in_range(None, "?", window, cx);
                assert_eq!(input.text(), "Привет 🎉 мир!?");
                assert!(input.undo(cx));
                assert_eq!(input.text(), "Привет 🎉 мир!");
                assert!(input.redo(cx));
                assert_eq!(input.text(), "Привет 🎉 мир!?");

                // Точная геометрия bounds_for_range и character_index_for_point.
                let bounds = Bounds::new(point(px(0.), px(0.)), size(px(240.), px(28.)));
                let range_bounds = input
                    .bounds_for_range(0..6, bounds, window, cx)
                    .expect("bounds for Привет");
                assert!(range_bounds.size.width > px(0.));
                let hit_idx = input
                    .character_index_for_point(point(px(2.), px(10.)), window, cx)
                    .expect("hit index");
                assert!(hit_idx <= 2);
            });
        });
    }

    #[crate::test]
    fn editable_text_receives_keyboard_events_for_focus_handle(cx: &mut TestAppContext) {
        let state = cx.new(|cx| EditableTextState::multi_line(cx));
        let state_clone = state.clone();
        let window = cx.add_window(move |_, _| EditableTestView { state: state_clone });
        let mut cx = VisualTestContext::from_window(window.into(), cx);
        cx.run_until_parked();

        state.update(&mut cx, |input, cx| {
            input.set_text("line1\nline2", cx);
        });
        cx.run_until_parked();

        cx.update(|window, cx| {
            state.read(cx).focus_handle(cx).focus(window);
        });
        cx.run_until_parked();

        // Перемещение курсора вверх на первую строку, затем выделение всего и удаление.
        cx.simulate_keystrokes("up");
        let caret_after_up = state.read_with(&cx, |input, _| input.cursor_offset());
        assert!(
            caret_after_up < "line1\n".len(),
            "курсор должен перейти на первую строку, получено {caret_after_up}"
        );

        cx.simulate_keystrokes("cmd-a backspace");
        assert_eq!(state.read_with(&cx, |input, _| input.text().to_owned()), "");
    }

    #[crate::test]
    fn refine_merge_text_preserves_font_fields_on_hover_color() {
        use crate::{FontWeight, Style, StyleRefinement, TextStyleRefinement, hsla};

        let mut base = Style::default();
        let mut initial = StyleRefinement::default();
        initial.text = Some(TextStyleRefinement {
            font_size: Some(px(11.).into()),
            font_family: Some("SF Mono".into()),
            font_weight: Some(FontWeight::MEDIUM),
            line_height: Some(px(16.).into()),
            color: Some(hsla(0., 0., 0.6, 1.)),
            ..Default::default()
        });
        base.refine_merge_text(&initial);

        let mut hover = StyleRefinement::default();
        hover.text = Some(TextStyleRefinement {
            color: Some(hsla(0., 0., 0.9, 1.)),
            ..Default::default()
        });
        base.refine_merge_text(&hover);

        assert_eq!(base.text.font_size, Some(px(11.).into()));
        assert_eq!(
            base.text.font_family.as_ref().map(SharedString::as_ref),
            Some("SF Mono")
        );
        assert_eq!(base.text.font_weight, Some(FontWeight::MEDIUM));
        assert_eq!(base.text.line_height, Some(px(16.).into()));
        assert_eq!(base.text.color, Some(hsla(0., 0., 0.9, 1.)));
    }

    #[crate::test]
    fn single_line_editable_text_respects_own_line_height_without_ancestor_line_height(
        cx: &mut TestAppContext,
    ) {
        struct CenteredInputView {
            state: Entity<EditableTextState>,
            ancestor_text_size: Option<Pixels>,
        }

        impl Render for CenteredInputView {
            fn render(
                &mut self,
                _window: &mut Window,
                _cx: &mut Context<Self>,
            ) -> impl IntoElement {
                let mut container = div().w(px(240.)).h(px(24.)).flex().items_center();
                if let Some(size) = self.ancestor_text_size {
                    container = container.text_size(size);
                }
                container.child(
                    editable_text("centered-input", self.state.clone())
                        .w_full()
                        .text_size(px(13.))
                        .line_height(px(18.))
                        .h(px(18.)),
                )
            }
        }

        for ancestor_text_size in [None, Some(px(13.))] {
            let state = cx.new(|cx| {
                let mut state = EditableTextState::single_line(cx);
                state.set_placeholder("Найти участника", cx);
                state
            });
            let state_clone = state.clone();
            let window = cx.add_window(move |_, _| CenteredInputView {
                state: state_clone,
                ancestor_text_size,
            });
            let mut cx = VisualTestContext::from_window(window.into(), cx);
            cx.run_until_parked();

            state.read_with(&cx, |input, _| {
                let layout = input
                    .last_layout
                    .as_ref()
                    .expect("layout must be cached after render");
                assert_eq!(
                    layout.line_height,
                    px(18.),
                    "ancestor_text_size={ancestor_text_size:?}"
                );
                assert_eq!(
                    layout.bounds.size.height,
                    px(18.),
                    "min_size.height must use refined style.text line_height, not ancestor window.line_height (ancestor_text_size={ancestor_text_size:?})"
                );
                let (caret_pos, caret_height) = input
                    .position_for_logical_offset(0)
                    .expect("caret position for empty placeholder input");
                let painted_center_y =
                    layout.bounds.origin.y + caret_pos.y + caret_height * 0.5;
                assert!(
                    (painted_center_y - px(12.)).abs() < px(0.01),
                    "expected vertical center 12px inside 24px container, got {painted_center_y:?} (bounds={:?}, ancestor_text_size={ancestor_text_size:?})",
                    layout.bounds
                );
            });
        }
    }

    #[crate::test]
    fn single_line_editable_text_centers_line_and_caret_when_taller_than_line_height(
        cx: &mut TestAppContext,
    ) {
        struct TallSingleLineView {
            state: Entity<EditableTextState>,
        }

        impl Render for TallSingleLineView {
            fn render(
                &mut self,
                _window: &mut Window,
                _cx: &mut Context<Self>,
            ) -> impl IntoElement {
                div().size(px(300.)).child(
                    text_input("tall-single-line", self.state.clone())
                        .w(px(240.))
                        .h(px(28.))
                        .text_size(px(13.))
                        .line_height(px(18.)),
                )
            }
        }

        let state = cx.new(|cx| {
            let mut state = EditableTextState::single_line(cx);
            state.set_placeholder("Плейсхолдер", cx);
            state
        });
        let state_clone = state.clone();
        let window = cx.add_window(move |_, _| TallSingleLineView { state: state_clone });
        let mut cx = VisualTestContext::from_window(window.into(), cx);
        cx.run_until_parked();

        state.read_with(&cx, |input, _| {
            let layout = input.last_layout.as_ref().expect("layout cached");
            assert_eq!(layout.bounds.size.height, px(28.));
            let (pos, line_height) = input.position_for_logical_offset(0).expect("caret pos");
            assert_eq!(line_height, px(18.));
            assert_eq!(pos.y, px(5.));
        });

        state.update(&mut cx, |input, cx| {
            input.set_text("Статус", cx);
        });
        cx.run_until_parked();

        cx.update(|window, cx| {
            state.update(cx, |input, cx| {
                let bounds = input.last_layout.as_ref().expect("layout cached").bounds;
                let range_bounds = input
                    .bounds_for_range(0..input.text().len(), bounds, window, cx)
                    .expect("range bounds");
                assert_eq!(range_bounds.origin.y, bounds.origin.y + px(5.));
                assert_eq!(range_bounds.size.height, px(18.));

                // Клик в верхнем поле центрирования должен попадать в текст по X, а не в индекс 0.
                let hit_end = input
                    .character_index_for_point(
                        point(bounds.origin.x + px(200.), bounds.origin.y + px(2.)),
                        window,
                        cx,
                    )
                    .expect("hit index");
                assert_eq!(hit_end, input.text().encode_utf16().count());
            });
        });
    }

    #[crate::test]
    fn multi_line_editable_text_stays_top_aligned_when_taller_than_line_height(
        cx: &mut TestAppContext,
    ) {
        struct TallMultiLineView {
            state: Entity<EditableTextState>,
        }

        impl Render for TallMultiLineView {
            fn render(
                &mut self,
                _window: &mut Window,
                _cx: &mut Context<Self>,
            ) -> impl IntoElement {
                div().size(px(300.)).child(
                    text_area("tall-multi-line", self.state.clone())
                        .w(px(240.))
                        .h(px(80.))
                        .text_size(px(13.))
                        .line_height(px(18.)),
                )
            }
        }

        let state = cx.new(|cx| {
            let mut state = EditableTextState::multi_line(cx);
            state.set_text("Первая строка", cx);
            state
        });
        let state_clone = state.clone();
        let window = cx.add_window(move |_, _| TallMultiLineView { state: state_clone });
        let mut cx = VisualTestContext::from_window(window.into(), cx);
        cx.run_until_parked();

        state.read_with(&cx, |input, _| {
            let (pos, line_height) = input.position_for_logical_offset(0).expect("caret pos");
            assert_eq!(line_height, px(18.));
            assert_eq!(pos.y, px(0.));
        });
    }
}
