//! One open document: its text and where it lives, the editor and preview
//! showing it, and everything that follows its edits (statistics, scroll
//! sync, spelling, crash recovery).

use std::{
    ops::Range,
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, Instant},
};

use gpui_kit::{
    App, AppContext as _, ClipboardEntry, ClipboardItem, Context, Entity, EntityInputHandler as _,
    EventEmitter, FocusHandle, Focusable as _, HighlightStyle, InteractiveElement as _,
    IntoElement, KeyDownEvent, ListOffset, MouseButton, MouseDownEvent, MouseMoveEvent,
    MouseUpEvent, ParentElement as _, Pixels, Point, Render, ScrollEvent, SharedString,
    Styled as _, Subscription, Task, Window,
    base::{
        TextView, TextViewState,
        input::{Diagnostic, DiagnosticSeverity},
    },
    component::{
        ActiveTheme as _, ElementExt as _, RopeExt as _,
        clipboard::Clipboard,
        input::{
            Backspace, Copy, Cut, Delete, Editor, EditorState, Enter, IndentInline, InputEvent,
            MoveDown, MoveLeft, MoveRight, MoveToEnd, MoveToStart, MoveUp, OutdentInline, Paste,
            Redo, SelectAll, TabSize, TextDecoration, TextDecorationCollection, Undo,
        },
        native_menu::NativeMenu,
        resizable::{h_resizable, resizable_panel},
        v_flex,
    },
    div, point,
    prelude::FluentBuilder as _,
    px, rems,
};

use crate::{
    actions::{AddToDictionary, CopyRichText, ReplaceMisspelling},
    analysis::{Analysis, content_hash},
    document::{LineEnding, display_name},
    format::{self, Edit},
    images, live,
    live_editor::{LiveEditor, LiveEditorEvent, Placement},
    preview_ext,
    session::{self, DiskStamp, Recovery},
    settings::Layout,
    smart_edit, spell,
    themes::AppSettings,
};

/// Widest the text column grows before extra width becomes margin.
const READABLE_WIDTH_REMS: f32 = 46.;
/// How long typing must pause before statistics and the outline refresh.
const ANALYSIS_DEBOUNCE: Duration = Duration::from_millis(120);
/// How long typing must pause before spelling is checked again.
const SPELL_DEBOUNCE: Duration = Duration::from_millis(400);
/// How long typing must pause before unsaved changes are written aside.
const RECOVERY_DEBOUNCE: Duration = Duration::from_secs(1);
/// Estimated jumps allowed before giving up on landing a target exactly.
const MAX_EDITOR_SCROLL_ATTEMPTS: u8 = 4;
/// How much of the text outside the current paragraph fades in focus mode.
const FOCUS_FADE: f32 = 0.7;

/// Which pane the other one follows while scroll sync is on.
///
/// The pane under the pointer, or the editor while typing, drives: its
/// scrolling moves the other pane, and scrolling it causes (the follower's
/// programmatic moves) never feed back.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum ScrollDriver {
    #[default]
    Editor,
    Preview,
}

/// A source position the editor is being scrolled to.
///
/// Lines off screen have no layout to measure, so the editor first jumps to
/// an estimate; once the line is laid out, the next pass lands on it exactly.
#[derive(Clone, Copy, Debug)]
struct EditorScrollTarget {
    /// Zero-based source line, with the fraction through it.
    line: f32,
    attempts: u8,
}

/// Something the workspace shows or acts on changed.
pub enum DocumentEvent {
    /// A message for the user, such as a failed image paste.
    Notify(SharedString),
}

/// Most undo steps kept in Live Preview.
const LIVE_UNDO_LIMIT: usize = 200;

/// A pause in typing longer than this starts a new undo step.
const LIVE_TYPING_PAUSE: Duration = Duration::from_secs(1);

pub struct DocumentView {
    editor: Entity<EditorState>,
    preview: Entity<TextViewState>,
    /// Parser configuration for the preview; built once so the preview can
    /// tell that it is unchanged between frames.
    markdown_extensions: gpui_kit::component::text::MarkdownExtensions,
    /// Strong roots for the preview extension cycle; dropped with the document.
    _extension_roots: preview_ext::ExtensionRoots,
    /// What the preview's nested views (alerts, HTML sections) need to know
    /// about the document.
    preview_env: Arc<crate::html_block::PreviewEnv>,

    /// Live Preview: the editor standing in for what's being edited, what
    /// that is, and what the preview knows of it.
    live_editor: Entity<LiveEditor>,
    live_editable: Option<live::Editable>,
    live_state: Arc<live::LiveState>,
    /// Set while the editor in place is filled from the document, so the
    /// change isn't written back.
    live_filling: bool,
    /// Changed to have the preview parse again when what's edited moves.
    parser_revision: u64,
    /// The document before each step of editing, to undo it, and what
    /// undoing took away, to redo.
    live_undo: Vec<(String, usize)>,
    live_redo: Vec<(String, usize)>,
    /// When typing last happened, and where, to make one undo step of it.
    live_typing: Option<(Instant, usize)>,
    /// Where the last left button press in Live Preview landed.
    live_press: Option<Point<Pixels>>,

    path: Option<PathBuf>,
    line_ending: LineEnding,
    /// The text last read from or written to disk.
    saved_hash: u64,
    dirty: bool,
    /// The file as last read or written, to notice other programs' changes.
    disk: Option<DiskStamp>,
    /// The current source, shared with the preview and background analysis.
    source: SharedString,
    revision: usize,
    analysis: Arc<Analysis>,
    analysis_task: Option<Task<()>>,
    /// A heading to show once the outline is known, from following a link.
    pending_anchor: Option<String>,

    recovery_id: String,
    recovery_written: bool,
    recovery_task: Option<Task<()>>,

    misspellings: Arc<Vec<spell::Misspelling>>,
    spell_task: Option<Task<()>>,
    /// Spelling was checked with this dictionary at this revision.
    spell_checked: Option<(usize, String)>,

    /// The caret as of the editor's last change, for code that runs while
    /// the editor is busy (its context menu).
    last_cursor: usize,
    focus_decorations: Option<TextDecorationCollection>,
    /// The paragraph left undimmed in focus mode.
    focus_block: Option<Range<usize>>,

    scroll_driver: ScrollDriver,
    /// Editor scroll position the preview was last aligned with.
    synced_editor_scroll: Option<(usize, Pixels)>,
    /// Preview scroll position the editor was last aligned with.
    synced_preview_scroll: Option<ListOffset>,
    editor_scroll_target: Option<EditorScrollTarget>,
    /// Row count of the preview when it was last aligned.
    synced_preview_rows: usize,
    /// In Live Preview, the text the preview last rendered and its
    /// top-level blocks.
    live_rows: Option<(String, Vec<Range<usize>>)>,
    /// Measured widths used to center the text column.
    editor_width: Pixels,
    preview_width: Pixels,
    _subscriptions: Vec<Subscription>,
}

impl EventEmitter<DocumentEvent> for DocumentView {}

impl DocumentView {
    /// A document showing `text`, saved at `path` when it has one.
    pub fn new(
        text: String,
        path: Option<PathBuf>,
        line_ending: LineEnding,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let settings = AppSettings::get(cx).clone();
        let editor = cx.new(|cx| {
            EditorState::new(window, cx)
                .language("markdown")
                .line_number(settings.line_numbers)
                .soft_wrap(settings.soft_wrap)
                .tab_size(TabSize {
                    tab_size: 2,
                    hard_tabs: false,
                })
                .indent_guides(false)
                .searchable(true)
                .placeholder(tr!("editor.placeholder"))
        });
        let preview = cx.new(|cx| TextViewState::markdown("", cx));

        let subscriptions = vec![
            cx.subscribe_in(&editor, window, |this, _, event: &InputEvent, _, cx| {
                if matches!(event, InputEvent::Change) {
                    this.on_text_changed(true, cx);
                }
            }),
            // The editor notifies when it scrolls or its caret moves.
            cx.observe(&editor, |this, editor, cx| {
                this.last_cursor = editor.read(cx).cursor();
                this.sync_preview(false, cx);
                this.update_focus_dimming(cx);
            }),
            // A re-parse can rebuild the preview's rows, which resets its
            // scroll position; realign once the new rows exist.
            cx.observe(&preview, |this, preview, cx| {
                this.keep_live_rows(&preview, cx);
                let rows = preview.read(cx).list_state().item_count();
                if rows != this.synced_preview_rows {
                    this.sync_preview(true, cx);
                }
            }),
            cx.observe_global_in::<AppSettings>(window, |this, window, cx| {
                this.apply_settings(window, cx);
                this.sync_preview(true, cx);
                cx.notify();
            }),
        ];

        let live_editor = cx.new(LiveEditor::new);
        live::register_editor(preview.entity_id(), &live_editor, cx);
        let mut subscriptions = subscriptions;
        subscriptions.push(cx.subscribe_in(
            &live_editor,
            window,
            |this, _, event: &LiveEditorEvent, window, cx| match event {
                LiveEditorEvent::Changed => this.live_changed(window, cx),
                LiveEditorEvent::Activate(offset) => {
                    let offset = *offset;
                    this.live_open_at(offset, window, cx);
                }
                LiveEditorEvent::Table { change, focus } => {
                    let (change, focus) = (change.clone(), *focus);
                    this.live_table_change(change, focus, window, cx);
                }
            },
        ));

        let preview_env = Arc::new(crate::html_block::PreviewEnv::default());
        let live_state = Arc::new(live::LiveState::default());
        let (markdown_extensions, extension_roots) =
            preview_ext::markdown_extensions(&preview, &preview_env, &live_state);
        let mut this = Self {
            editor,
            markdown_extensions,
            _extension_roots: extension_roots,
            preview_env,
            live_editor,
            live_editable: None,
            live_state,
            live_filling: false,
            parser_revision: 0,
            live_undo: Vec::new(),
            live_redo: Vec::new(),
            live_typing: None,
            live_press: None,
            preview,
            path: None,
            line_ending: LineEnding::Lf,
            saved_hash: content_hash(""),
            dirty: false,
            disk: None,
            source: SharedString::default(),
            revision: 0,
            analysis: Arc::default(),
            analysis_task: None,
            pending_anchor: None,
            recovery_id: session::new_recovery_id(),
            recovery_written: false,
            recovery_task: None,
            misspellings: Arc::default(),
            spell_task: None,
            spell_checked: None,
            last_cursor: 0,
            focus_decorations: None,
            focus_block: None,
            scroll_driver: ScrollDriver::Editor,
            synced_editor_scroll: None,
            synced_preview_scroll: None,
            editor_scroll_target: None,
            synced_preview_rows: 0,
            live_rows: None,
            editor_width: px(0.),
            preview_width: px(0.),
            _subscriptions: subscriptions,
        };
        this.load_text(text, path, line_ending, window, cx);
        this
    }

    // ---------------------------------------------------------------------
    // State

    pub fn editor(&self) -> &Entity<EditorState> {
        &self.editor
    }

    pub fn path(&self) -> Option<&PathBuf> {
        self.path.as_ref()
    }

    pub fn is_dirty(&self) -> bool {
        self.dirty
    }

    pub fn source(&self) -> &SharedString {
        &self.source
    }

    pub fn analysis(&self) -> &Arc<Analysis> {
        &self.analysis
    }

    pub fn line_ending(&self) -> LineEnding {
        self.line_ending
    }

    pub fn disk_stamp(&self) -> Option<DiskStamp> {
        self.disk
    }

    pub fn saved_hash(&self) -> u64 {
        self.saved_hash
    }

    pub fn recovery_id(&self) -> Option<&str> {
        self.recovery_written.then_some(self.recovery_id.as_str())
    }

    pub fn name(&self) -> String {
        display_name(self.path.as_ref())
    }

    pub fn dir(&self) -> Option<PathBuf> {
        self.path
            .as_ref()
            .and_then(|path| path.parent())
            .map(Path::to_path_buf)
    }

    /// An untitled document nobody has typed into, which opening a file may
    /// replace without asking.
    pub fn is_blank(&self) -> bool {
        self.path.is_none() && !self.dirty
    }

    pub fn cursor(&self, cx: &App) -> usize {
        self.editor.read(cx).cursor()
    }

    pub fn set_cursor(&mut self, offset: usize, window: &mut Window, cx: &mut Context<Self>) {
        self.editor.update(cx, |editor, cx| {
            let offset = floor_char_boundary(&editor.value(), offset);
            editor.set_selected_range(offset..offset, cx);
            let position = editor.text().offset_to_position(offset);
            editor.set_cursor_position(position, window, cx);
        });
    }

    /// Replace the document with `text` read from `path`.
    fn load_text(
        &mut self,
        text: String,
        path: Option<PathBuf>,
        line_ending: LineEnding,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.saved_hash = content_hash(&text);
        self.disk = path.as_deref().and_then(DiskStamp::of);
        self.path = path;
        self.line_ending = line_ending;
        self.dirty = false;
        self.synced_editor_scroll = None;
        self.editor
            .update(cx, |editor, cx| editor.set_value(text, window, cx));
        // `set_value` does not emit a change event.
        self.on_text_changed(false, cx);
        self.dirty = false;
        self.live_reopen(window, cx);
    }

    /// The whole text was replaced: in Live Preview, edit the block at the
    /// caret afresh, without undo steps for text that isn't the same.
    fn live_reopen(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.live_editable.is_some() {
            self.live_undo.clear();
            self.live_redo.clear();
            let caret = self.editor.read(cx).cursor();
            self.live_open_at(caret, window, cx);
        }
    }

    /// Restore unsaved text recovered after a crash; it stays unsaved.
    pub fn restore_unsaved(
        &mut self,
        id: String,
        recovery: Recovery,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let saved = recovery
            .path
            .as_deref()
            .and_then(|path| crate::document::load(path).ok());
        self.path = recovery.path;
        self.disk = self.path.as_deref().and_then(DiskStamp::of);
        self.line_ending = if recovery.crlf {
            LineEnding::CrLf
        } else {
            LineEnding::Lf
        };
        self.saved_hash = saved.map_or(content_hash(""), |saved| content_hash(&saved.text));
        self.recovery_id = id;
        self.recovery_written = true;
        self.editor
            .update(cx, |editor, cx| editor.set_value(recovery.text, window, cx));
        self.on_text_changed(false, cx);
        self.live_reopen(window, cx);
    }

    /// Show `text`, which another program saved to the document's file,
    /// keeping the caret where it was.
    pub fn reload(
        &mut self,
        text: String,
        line_ending: LineEnding,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let cursor = self.cursor(cx);
        let path = self.path.clone();
        self.load_text(text, path, line_ending, window, cx);
        self.set_cursor(cursor, window, cx);
        self.live_reopen(window, cx);
        self.discard_recovery();
    }

    /// Accept the file on disk as it is now without reloading it.
    pub fn set_disk_stamp(&mut self, stamp: Option<DiskStamp>) {
        self.disk = stamp;
    }

    /// The file was deleted or moved away: the text only exists here now.
    pub fn mark_missing(&mut self, cx: &mut Context<Self>) {
        self.disk = None;
        self.saved_hash = content_hash("\u{0}missing");
        self.dirty = true;
        self.schedule_recovery(cx);
        cx.notify();
    }

    fn on_text_changed(&mut self, debounce: bool, cx: &mut Context<Self>) {
        let source = self.editor.read(cx).value();
        self.preview
            .update(cx, |preview, cx| preview.set_text(&source, cx));
        self.source = source;
        // Assume an edit until the analysis can tell the text matches disk.
        self.dirty = true;
        self.set_scroll_driver(ScrollDriver::Editor);
        self.revision += 1;
        self.focus_block = None;
        self.schedule_analysis(debounce, cx);
        cx.notify();
    }

    /// Recompute statistics, the outline and the block index off the UI
    /// thread once typing pauses. Stale results are discarded.
    fn schedule_analysis(&mut self, debounce: bool, cx: &mut Context<Self>) {
        let revision = self.revision;
        let source = self.source.clone();
        self.analysis_task = Some(cx.spawn(async move |this, cx| {
            if debounce {
                cx.background_executor().timer(ANALYSIS_DEBOUNCE).await;
            }
            let analysis = cx
                .background_executor()
                .spawn(async move { Analysis::of(&source) })
                .await;
            _ = this.update(cx, |this, cx| {
                if this.revision != revision {
                    return;
                }
                this.dirty = analysis.content_hash != this.saved_hash;
                this.analysis = Arc::new(analysis);
                this.analysis_task = None;
                if this.dirty {
                    this.schedule_recovery(cx);
                } else {
                    this.discard_recovery();
                }
                this.schedule_spell_check(true, cx);
                this.sync_preview(true, cx);
                cx.notify();
            });
        }));
    }

    // ---------------------------------------------------------------------
    // Saving and recovery

    /// The file was renamed or moved to `path` (from the file sidebar).
    pub fn moved_to(&mut self, path: PathBuf, cx: &mut Context<Self>) {
        self.disk = DiskStamp::of(&path);
        self.path = Some(path);
        cx.notify();
    }

    /// Write the current text to `path`, which becomes the document's.
    pub fn write_to(&mut self, path: &Path, cx: &mut Context<Self>) -> std::io::Result<()> {
        let text = self.editor.read(cx).value();
        crate::document::save(path, &text, self.line_ending)?;
        self.saved_hash = content_hash(&text);
        self.dirty = self.source.as_ref() != text.as_ref();
        self.path = Some(path.to_path_buf());
        self.disk = DiskStamp::of(path);
        if !self.dirty {
            self.discard_recovery();
        }
        cx.notify();
        Ok(())
    }

    /// Write unsaved changes aside once typing pauses, so a crash can't lose
    /// them.
    fn schedule_recovery(&mut self, cx: &mut Context<Self>) {
        let revision = self.revision;
        self.recovery_task = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(RECOVERY_DEBOUNCE).await;
            let Ok(Some((id, recovery))) = this.read_with(cx, |this, _| {
                (this.dirty && this.revision == revision).then(|| {
                    (
                        this.recovery_id.clone(),
                        Recovery {
                            path: this.path.clone(),
                            text: this.source.to_string(),
                            crlf: this.line_ending == LineEnding::CrLf,
                        },
                    )
                })
            }) else {
                return;
            };
            let written = cx
                .background_executor()
                .spawn(async move { session::write_recovery(&id, &recovery).is_ok() })
                .await;
            _ = this.update(cx, |this, _| {
                this.recovery_written |= written;
                this.recovery_task = None;
            });
        }));
    }

    /// Forget the unsaved changes written aside: they were saved or thrown
    /// away.
    pub fn discard_recovery(&mut self) {
        self.recovery_task = None;
        if self.recovery_written {
            session::remove_recovery(&self.recovery_id);
            self.recovery_written = false;
        }
    }

    // ---------------------------------------------------------------------
    // Settings

    fn apply_settings(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let settings = AppSettings::get(cx).clone();
        if Self::is_live(cx) && self.live_editable.is_none() {
            let caret = self.editor.read(cx).cursor();
            self.live_open_at(caret, window, cx);
        } else if !Self::is_live(cx) && self.live_editable.is_some() {
            self.live_close(window, cx);
        }
        self.editor.update(cx, |editor, cx| {
            editor.set_soft_wrap(settings.soft_wrap, window, cx);
            editor.set_line_number(settings.line_numbers && !settings.focus_mode, window, cx);
            editor.set_folding(!settings.focus_mode, window, cx);
        });
        self.schedule_spell_check(false, cx);
        self.focus_block = None;
        self.update_focus_dimming(cx);
    }

    // ---------------------------------------------------------------------
    // Spelling

    fn spell_language(cx: &App) -> Option<String> {
        let settings = AppSettings::get(cx);
        settings.spell_check.then(|| {
            settings
                .spell_language
                .clone()
                .unwrap_or_else(spell::default_language)
        })
    }

    /// Check spelling in the background, after a pause when `debounce`.
    fn schedule_spell_check(&mut self, debounce: bool, cx: &mut Context<Self>) {
        let Some(language) = Self::spell_language(cx) else {
            if self.spell_checked.take().is_some() || !self.misspellings.is_empty() {
                self.spell_task = None;
                self.misspellings = Arc::default();
                self.show_misspellings(cx);
            }
            return;
        };
        if self.spell_checked.as_ref() == Some(&(self.revision, language.clone())) {
            return;
        }
        let revision = self.revision;
        let source = self.source.clone();
        self.spell_task = Some(cx.spawn(async move |this, cx| {
            if debounce {
                cx.background_executor().timer(SPELL_DEBOUNCE).await;
            }
            let checked_language = language.clone();
            let found = cx
                .background_executor()
                .spawn(async move {
                    spell::dictionary(&language)
                        .map(|dictionary| spell::check(&source, &dictionary))
                        .unwrap_or_default()
                })
                .await;
            _ = this.update(cx, |this, cx| {
                if this.revision != revision {
                    return;
                }
                this.spell_task = None;
                this.spell_checked = Some((revision, checked_language));
                this.misspellings = Arc::new(found);
                this.show_misspellings(cx);
            });
        }));
    }

    /// Check spelling again, now: the dictionary or the personal word list
    /// changed.
    pub fn recheck_spelling(&mut self, cx: &mut Context<Self>) {
        self.spell_checked = None;
        self.schedule_spell_check(false, cx);
    }

    fn show_misspellings(&mut self, cx: &mut Context<Self>) {
        let misspellings = self.misspellings.clone();
        self.editor.update(cx, |editor, cx| {
            let text = editor.text().clone();
            let Some(diagnostics) = editor.diagnostics_mut() else {
                return;
            };
            diagnostics.reset(&text);
            diagnostics.extend(misspellings.iter().map(|misspelling| {
                Diagnostic::new(
                    text.offset_to_position(misspelling.range.start)
                        ..text.offset_to_position(misspelling.range.end),
                    tr!("spell.unknown", word = misspelling.word),
                )
                .with_severity(DiagnosticSeverity::Info)
                .with_source(tr!("menu.spelling"))
            }));
            cx.notify();
        });
    }

    fn misspelling_at(&self, offset: usize) -> Option<&spell::Misspelling> {
        self.misspellings.iter().find(|misspelling| {
            misspelling.range.start <= offset && offset <= misspelling.range.end
        })
    }

    /// Replace a misspelled word with a suggestion, if the text there is
    /// still that word.
    pub fn replace_misspelling(
        &mut self,
        action: &ReplaceMisspelling,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let range = action.start..action.end;
        if self.source.get(range.clone()) != Some(action.word.as_ref()) {
            return;
        }
        self.editor.update(cx, |editor, cx| {
            editor.set_selected_range(range, cx);
            editor.replace(action.with.to_string(), window, cx);
        });
    }

    /// The editor's context menu: spelling suggestions for the word under
    /// the pointer, then the usual edit commands.
    fn context_menu(&self, menu: NativeMenu, cx: &App) -> NativeMenu {
        let mut menu = menu;
        // The editor is mid-update when it asks for its menu; a right-click
        // has already moved the caret to the word clicked.
        let cursor = self.last_cursor;
        if let Some(misspelling) = self.misspelling_at(cursor).cloned()
            && let Some(language) = Self::spell_language(cx)
            && let Some(dictionary) = spell::dictionary(&language)
        {
            let suggestions = spell::suggest(&dictionary, &misspelling.word);
            if suggestions.is_empty() {
                menu = menu.menu_with_disabled(
                    tr!("spell.no_suggestions"),
                    true,
                    Box::new(AddToDictionary(misspelling.word.clone().into())),
                );
            }
            for suggestion in suggestions {
                menu = menu.menu(
                    suggestion.clone(),
                    Box::new(ReplaceMisspelling {
                        start: misspelling.range.start,
                        end: misspelling.range.end,
                        word: misspelling.word.clone().into(),
                        with: suggestion.into(),
                    }),
                );
            }
            menu = menu
                .menu(
                    tr!("spell.add", word = misspelling.word),
                    Box::new(AddToDictionary(misspelling.word.into())),
                )
                .separator();
        }
        menu.menu(tr!("menu.cut"), Box::new(Cut))
            .menu(tr!("menu.copy"), Box::new(Copy))
            .menu(tr!("menu.paste"), Box::new(Paste))
            .separator()
            .menu(tr!("menu.copy_rich"), Box::new(CopyRichText))
            .separator()
            .menu(tr!("menu.select_all"), Box::new(SelectAll))
    }

    // ---------------------------------------------------------------------
    // Focus mode

    /// In focus mode, fade everything but the paragraph with the caret.
    fn update_focus_dimming(&mut self, cx: &mut Context<Self>) {
        let focus_mode = AppSettings::get(cx).focus_mode;
        if !focus_mode {
            if let Some(decorations) = self.focus_decorations.take() {
                decorations.clear(cx);
            }
            self.focus_block = None;
            return;
        }
        let cursor = self.cursor(cx);
        if self
            .focus_block
            .as_ref()
            .is_some_and(|block| block.start <= cursor && cursor <= block.end)
        {
            return;
        }
        let block = paragraph_at(&self.source, cursor);
        let len = self.source.len();
        let fade = HighlightStyle {
            fade_out: Some(FOCUS_FADE),
            ..HighlightStyle::default()
        };
        let decorations: Vec<TextDecoration> = [0..block.start, block.end..len]
            .into_iter()
            .filter(|range| !range.is_empty())
            .map(|range| TextDecoration::new(range, fade))
            .collect();
        self.focus_block = Some(block);
        match &self.focus_decorations {
            Some(collection) => collection.set(decorations, cx),
            None => {
                let collection = self.editor.update(cx, |editor, cx| {
                    editor.create_decorations_collection(decorations, cx)
                });
                self.focus_decorations = Some(collection);
            }
        }
    }

    // ---------------------------------------------------------------------
    // Live Preview

    pub fn is_live(cx: &App) -> bool {
        let settings = AppSettings::get(cx);
        settings.layout == Layout::Live && !settings.focus_mode
    }

    /// Where keyboard focus belongs in the current layout.
    pub fn focus_target(&self, cx: &App) -> FocusHandle {
        // By the layout, not whether a block is open: a layout just chosen
        // opens or closes the block editor after focus is given.
        if Self::is_live(cx) {
            self.live_editor.focus_handle(cx)
        } else if Self::shows_editor(cx) {
            self.editor.focus_handle(cx)
        } else {
            self.preview.read(cx).focus_handle().clone()
        }
    }

    /// Edit the part of the document holding `offset` (a caret position).
    fn live_open_at(&mut self, offset: usize, window: &mut Window, cx: &mut Context<Self>) {
        let source = self.editor.read(cx).value().to_string();
        let editable = live::editable_at(&source, offset);
        self.live_open(editable, offset..offset, window, cx);
    }

    /// Edit `editable` in place, with `selection` (in the source) selected.
    fn live_open(
        &mut self,
        editable: live::Editable,
        selection: Range<usize>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let source = self.editor.read(cx).value().to_string();
        let range = editable.range.start.min(source.len())..editable.range.end.min(source.len());
        let local = |offset: usize| offset.clamp(range.start, range.end) - range.start;
        let local_selection = local(selection.start)..local(selection.end);
        let text = source[range.clone()].to_string();
        let mode = editable.mode();
        let frame = live::frame_for(&source, &editable);
        let prefix = editable.line_prefix.clone();
        self.live_typing = None;
        self.live_filling = true;
        self.live_editor.update(cx, |editor, cx| {
            editor.set_value(text, range.start, mode, frame, prefix, cx);
            editor.set_selected_range(local_selection.clone(), cx);
            editor.focus(window, cx);
        });
        self.live_filling = false;
        let caret = range.start + local_selection.end;
        self.editor.update(cx, |editor, cx| {
            // The editor in place has none, so the two stay alike.
            editor.set_auto_close(false, window, cx);
            editor.set_selected_range(caret..caret, cx);
        });
        // The block it's in, whose other paragraphs the editor draws too.
        let focus = match &editable.target {
            live::Target::Blank { block, .. } | live::Target::Empty { block } => {
                Some(block.clone())
            }
            _ => live::blocks(&source).into_iter().find(|block| {
                block.start <= editable.range.start && editable.range.start <= block.end
            }),
        };
        self.live_state.set_focus(focus);
        self.live_state.set(Some(editable.clone()));
        self.live_editable = Some(editable);
        self.reparse_preview();
        cx.notify();
    }

    /// A parse that changes how many top-level blocks there are rebuilds the
    /// preview's rows, scrolled back to the top. In Live Preview, where the
    /// preview is what's scrolled, tell the rows which blocks changed first,
    /// so the rest keep their place and the scroll position.
    fn keep_live_rows(&mut self, preview: &Entity<TextViewState>, cx: &mut Context<Self>) {
        if !Self::is_live(cx) {
            self.live_rows = None;
            return;
        }
        let preview = preview.read(cx);
        let rendered = preview.rendered_text();
        let source = rendered.source();
        if self
            .live_rows
            .as_ref()
            .is_some_and(|(text, _)| text == source)
        {
            return;
        }
        let blocks = live::blocks(source);
        let Some((old_source, old)) = self.live_rows.replace((source.to_string(), blocks.clone()))
        else {
            return;
        };
        let new = &blocks;
        let list = preview.list_state();
        if old.len() == new.len() || list.item_count() != old.len() {
            return;
        }
        let (replaced, count) = live::changed_blocks(&old_source, &old, source, new);
        // Measured again in place, the rows keep an offset inside them.
        if !replaced.is_empty() {
            list.remeasure_items(replaced.clone());
        }
        if count > replaced.len() {
            list.splice(replaced.end..replaced.end, count - replaced.len());
        } else {
            list.splice(replaced.start + count..replaced.end, 0);
        }
    }

    fn live_close(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(editable) = self.live_editable.take() {
            let caret = editable.range.start + self.live_editor.read(cx).cursor();
            self.editor.update(cx, |editor, cx| {
                editor.set_selected_range(caret..caret, cx);
                editor.set_auto_close(true, window, cx);
            });
        }
        self.live_undo.clear();
        self.live_redo.clear();
        self.live_typing = None;
        self.live_state.set(None);
        self.live_state.set_focus(None);
        self.reparse_preview();
        cx.notify();
    }

    /// Have the preview parse again, as what's being edited moved.
    fn reparse_preview(&mut self) {
        self.parser_revision += 1;
        self.markdown_extensions = self
            .markdown_extensions
            .clone()
            .parser_revision(self.parser_revision);
    }

    /// Keep the document as it is, to undo what comes next.
    fn live_push_undo(&mut self, text: String, caret: usize) {
        self.live_undo.push((text, caret));
        if self.live_undo.len() > LIVE_UNDO_LIMIT {
            self.live_undo.remove(0);
        }
        self.live_redo.clear();
    }

    /// The editor in place changed: make the same change to the document.
    fn live_changed(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.live_filling {
            return;
        }
        let Some(editable) = self.live_editable.clone() else {
            return;
        };
        let region = editable.range.clone();
        let source = self.editor.read(cx).value().to_string();
        let Some(old) = source.get(region.clone()) else {
            return;
        };
        let new = self.live_editor.read(cx).value().to_string();
        let (range, inserted) = live::diff(old, &new);
        if range.is_empty() && inserted.is_empty() {
            return;
        }
        let changed = region.start + range.start..region.start + range.end;
        // Typing a character at a time is one step to undo, until a pause
        // or a move elsewhere.
        let typing = inserted.chars().count() <= 1 && old[range.clone()].chars().count() <= 1;
        let continues = typing
            && self.live_typing.is_some_and(|(at, place)| {
                at.elapsed() < LIVE_TYPING_PAUSE && place == region.start
            });
        if !continues {
            self.live_push_undo(source.clone(), changed.start);
        }
        self.live_typing = typing.then(|| (Instant::now(), region.start));

        let utf16 = live::utf16_range(&source, &changed);
        let inserted = inserted.to_string();
        let caret = region.start + self.live_editor.read(cx).cursor();
        self.live_filling = true;
        self.editor.update(cx, |editor, cx| {
            // As typed, so the editor's undo groups it as typing.
            editor.replace_text_in_range(Some(utf16), &inserted, window, cx);
            editor.set_selected_range(caret..caret, cx);
        });
        self.live_filling = false;

        // What's edited now: the same part, grown or shrunk, or something
        // the edit made of it (a blank line splits a paragraph, `- ` starts
        // a list item), which is then edited instead.
        let source = self.editor.read(cx).value().to_string();
        let grown = live::Editable {
            range: region.start..region.start + new.len(),
            ..editable
        };
        let now = live::editable_at(&source, caret);
        if now.same_place(&grown) && now.range == grown.range {
            self.live_state.set(Some(now.clone()));
            self.live_editable = Some(now);
        } else {
            let selection = self.live_editor.read(cx).selected_range();
            let selection = region.start + selection.start..region.start + selection.end;
            self.live_open(now, selection, window, cx);
        }
        self.live_reveal(window, cx);
    }

    /// Arrow keys at the edge of what's edited move to the part next to it.
    /// Returns whether the key was handled.
    fn live_move(
        &mut self,
        direction: live::Direction,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some(editable) = self.live_editable.clone() else {
            return false;
        };
        if !self.live_editor.focus_handle(cx).is_focused(window) {
            return false;
        }
        let editor = self.live_editor.read(cx);
        let selection = editor.selected_range();
        let len = editor.value().len();
        let at_edge = selection.is_empty()
            && match direction {
                live::Direction::Left => selection.start == 0,
                live::Direction::Right => selection.end == len,
                live::Direction::Up => editor.on_edge_row(true),
                live::Direction::Down => editor.on_edge_row(false),
            };
        if !at_edge {
            return false;
        }
        let x = editor.caret_x();
        let source = self.editor.read(cx).value().to_string();
        let Some(target) = live::neighbor(&source, &editable, direction) else {
            return false;
        };
        let up = matches!(direction, live::Direction::Up | live::Direction::Left);
        let caret = if up {
            target.range.end
        } else {
            target.range.start
        };
        self.live_open(target, caret..caret, window, cx);
        if let (live::Direction::Up | live::Direction::Down, Some(x)) = (direction, x) {
            self.live_editor.update(cx, |editor, cx| {
                editor.place(Placement { x, last_row: up }, cx)
            });
        }
        self.live_reveal(window, cx);
        true
    }

    /// Ctrl-Home and Ctrl-End go to the document's start and end.
    fn live_document_edge(
        &mut self,
        end: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        if self.live_editable.is_none() {
            return false;
        }
        let at = if end {
            self.editor.read(cx).value().len()
        } else {
            0
        };
        self.live_open_at(at, window, cx);
        self.live_reveal(window, cx);
        true
    }

    /// Backspace at the start of what's edited, or Delete at its end:
    /// remove a list item's marker, or join it to the paragraph or heading
    /// next to it, as word processors do. Returns whether the key was
    /// handled.
    fn live_join(&mut self, backward: bool, window: &mut Window, cx: &mut Context<Self>) -> bool {
        let Some(editable) = self.live_editable.clone() else {
            return false;
        };
        if !self.live_editor.focus_handle(cx).is_focused(window) {
            return false;
        }
        let selection = self.live_editor.read(cx).selected_range();
        let len = self.live_editor.read(cx).value().len();
        let at_edge = if backward {
            selection == (0..0)
        } else {
            selection == (len..len)
        };
        if !at_edge {
            return false;
        }
        if matches!(editable.target, live::Target::Cell { .. }) {
            // Cells keep to themselves, unless cells are selected, which the
            // editor clears.
            return !self.live_editor.read(cx).has_cell_selection();
        }
        let source = self.editor.read(cx).value().to_string();
        let line_start = source[..editable.range.start]
            .rfind('\n')
            .map_or(0, |ix| ix + 1);
        let marker = &source[line_start..editable.range.start];
        if backward
            && matches!(
                editable.target,
                live::Target::Paragraph | live::Target::Empty { .. }
            )
            && !marker.trim().is_empty()
            && !marker.trim_start().starts_with('>')
        {
            // A list item's text: its marker goes first.
            let at = line_start;
            self.apply(
                Edit {
                    range: line_start..editable.range.start,
                    text: String::new(),
                    selection: at..at,
                },
                window,
                cx,
            );
            return true;
        }
        let direction = if backward {
            live::Direction::Left
        } else {
            live::Direction::Right
        };
        let Some(other) = live::neighbor(&source, &editable, direction) else {
            return true;
        };
        let joinable = |target: &live::Target| {
            matches!(
                target,
                live::Target::Paragraph
                    | live::Target::Heading(_)
                    | live::Target::Empty { .. }
                    | live::Target::Blank { .. }
            )
        };
        if !joinable(&editable.target) || !joinable(&other.target) {
            // Next to code or a table: just go there.
            let caret = if backward {
                other.range.end
            } else {
                other.range.start
            };
            self.live_open(other, caret..caret, window, cx);
            return true;
        }
        let (range, caret) = if backward {
            (other.range.end..editable.range.start, other.range.end)
        } else {
            (editable.range.end..other.range.start, editable.range.end)
        };
        self.apply(
            Edit {
                range,
                text: String::new(),
                selection: caret..caret,
            },
            window,
            cx,
        );
        true
    }

    /// Where the line with the marker of the list item being edited starts,
    /// if a list item's text is being edited.
    fn live_item_line(&self, cx: &App) -> Option<usize> {
        let editable = self.live_editable.as_ref()?;
        if !matches!(
            editable.target,
            live::Target::Paragraph | live::Target::Empty { .. }
        ) {
            return None;
        }
        let source = self.editor.read(cx).value();
        let start = source[..editable.range.start]
            .rfind('\n')
            .map_or(0, |ix| ix + 1);
        let marker = source[start..editable.range.start].trim_start_matches(['>', ' ', '\t']);
        smart_edit::next_list_marker(marker).map(|_| start)
    }

    /// Enter in Live Preview. In a list item's text it starts a new item,
    /// taking the text after the caret, from any of the item's lines; on
    /// an empty item or quote line it ends the list or quote; in a
    /// paragraph or heading the editor starts a new paragraph (returning
    /// `false`); elsewhere (tables, code) it works as in the editor.
    fn live_enter(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        if !self.live_editor.focus_handle(cx).is_focused(window) {
            return false;
        }
        let Some(editable) = self.live_editable.clone() else {
            return false;
        };
        let (text, selection) = self.editing(cx);
        let line = text[..editable.range.start]
            .rfind('\n')
            .map_or(0, |ix| ix + 1);
        let prefix = &text[line..editable.range.start];
        let lead_len = prefix.len() - prefix.trim_start_matches(['>', ' ', '\t']).len();
        let lead = &prefix[..lead_len];
        let own = text[editable.range.clone()].trim();
        let empty = own.is_empty() || matches!(own, "[ ]" | "[x]" | "[X]");
        match &editable.target {
            live::Target::Empty { .. } | live::Target::Paragraph if empty => {
                // Nothing in it: Enter ends the list or quote. A nested
                // item steps out a level, as in the editor.
                if lead.contains([' ', '\t']) && !lead.contains('>') {
                    return self.smart_key(smart_edit::enter, window, cx);
                }
                let end = text[line..].find('\n').map_or(text.len(), |ix| line + ix);
                // The line becomes a blank one after a blank line, for a
                // paragraph rather than more of what's before. An empty
                // quote line before it goes too.
                let mut start = line;
                if let Some(previous) = line.checked_sub(1) {
                    let previous_start = text[..previous].rfind('\n').map_or(0, |ix| ix + 1);
                    let previous_line = &text[previous_start..previous];
                    if previous_line.contains('>')
                        && previous_line.trim_matches(['>', ' ', '\t']).is_empty()
                    {
                        start = previous_start;
                    }
                }
                let (range, insert) = match start.checked_sub(1) {
                    Some(newline) => (newline..end, "\n\n"),
                    None => (0..end, ""),
                };
                let caret = range.start + insert.len();
                self.apply(
                    Edit {
                        range,
                        text: insert.to_string(),
                        selection: caret..caret,
                    },
                    window,
                    cx,
                );
                true
            }
            live::Target::Paragraph => {
                let Some(marker) = self
                    .live_item_line(cx)
                    .and_then(|_| smart_edit::next_list_marker(&prefix[lead_len..]))
                else {
                    // A paragraph (in a quote too): the editor starts the
                    // next one.
                    return false;
                };
                let insert = format!("\n{lead}{marker}");
                let caret = selection.start + insert.len();
                self.apply(
                    Edit {
                        range: selection,
                        text: insert,
                        selection: caret..caret,
                    },
                    window,
                    cx,
                );
                true
            }
            live::Target::Heading(_) => false,
            _ => self.smart_key(smart_edit::enter, window, cx),
        }
    }

    /// Change the rows and columns of the table being edited, then edit
    /// the cell at `focus` (row, column).
    fn live_table_change(
        &mut self,
        change: smart_edit::TableChange,
        focus: (usize, usize),
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(editable) = self.live_editable.clone() else {
            return;
        };
        let text = self.editor.read(cx).value().to_string();
        if let Some(edit) = smart_edit::change_table(&text, editable.range.start, change, focus) {
            self.apply(edit, window, cx);
        }
    }

    /// Undo or redo in Live Preview, a step of editing at a time.
    fn live_history(&mut self, redo: bool, window: &mut Window, cx: &mut Context<Self>) -> bool {
        if self.live_editable.is_none() || !self.live_editor.focus_handle(cx).is_focused(window) {
            return false;
        }
        let step = if redo {
            self.live_redo.pop()
        } else {
            self.live_undo.pop()
        };
        let Some((text, at)) = step else {
            return true;
        };
        let current = self.editor.read(cx).value().to_string();
        let caret = self.editing(cx).1.end;
        if redo {
            self.live_undo.push((current, caret));
        } else {
            self.live_redo.push((current, caret));
        }
        self.live_filling = true;
        self.editor
            .update(cx, |editor, cx| editor.replace_all(text, window, cx));
        self.live_filling = false;
        self.live_open_at(at, window, cx);
        self.live_reveal(window, cx);
        true
    }

    /// Keep the caret in view, once the editor is drawn where it now is.
    fn live_reveal(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.live_reveal_after(8, window, cx);
    }

    fn live_reveal_after(&mut self, frames: u8, window: &mut Window, cx: &mut Context<Self>) {
        let document = cx.entity().downgrade();
        window.on_next_frame(move |window, cx| {
            _ = document.update(cx, |this, cx| {
                let Some(caret) = this.live_editor.read(cx).caret_bounds() else {
                    if frames > 0 {
                        this.live_reveal_after(frames - 1, window, cx);
                    }
                    return;
                };
                let list = this.preview.read(cx).list_state().clone();
                let view = list.viewport_bounds();
                let margin = caret.size.height;
                let delta = if caret.top() < view.top() + margin {
                    caret.top() - view.top() - margin
                } else if caret.bottom() > view.bottom() - margin {
                    caret.bottom() - view.bottom() + margin
                } else {
                    return;
                };
                list.scroll_by(delta);
                cx.notify();
            });
        });
    }

    /// A click in Live Preview's rendered text edits what was clicked, at
    /// the character clicked; links are followed instead.
    fn live_click(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let press = self.live_press.take();
        if self.live_editable.is_none() {
            return;
        }
        if self
            .live_editor
            .update(cx, |editor, _| editor.take_control_press())
        {
            // A button of the editor's own.
            return;
        }
        if crate::links::take_link_clicked() {
            // Keep typing where the caret was after following the link (or
            // after the dialog asking first, which gives focus back on
            // closing).
            self.live_editor
                .update(cx, |editor, cx| editor.focus(window, cx));
            return;
        }
        if let Some(range) = self.preview.read(cx).selected_source_range() {
            if range.is_empty() {
                self.preview
                    .update(cx, |preview, cx| preview.clear_selection(cx));
                self.live_open_at(range.start, window, cx);
            }
            // Otherwise text was selected, to copy.
            return;
        }
        let Some(press) = press else {
            return;
        };
        if self.live_editor.read(cx).contains(press) {
            // The editor handles its own clicks.
            return;
        }
        // The block under the click, which the preview lists one to a row.
        let source = self.editor.read(cx).value().to_string();
        let blocks = live::blocks(&source);
        let list = self.preview.read(cx).list_state().clone();
        if list.item_count() != blocks.len() {
            return;
        }
        let Some(ix) = (0..blocks.len()).find(|&ix| {
            list.bounds_for_item(ix)
                .is_some_and(|row| row.top() <= press.y && press.y < row.bottom())
        }) else {
            return;
        };
        let block = blocks[ix].clone();
        if self.live_state.focus().as_ref() == Some(&block)
            && let Some(offset) = self.live_editor.read(cx).locate(press)
        {
            // Another paragraph of the list or quote being edited, which the
            // editor draws too.
            self.live_open_at(offset, window, cx);
            return;
        }
        // Another block: open it drawn as the preview draws it, then put the
        // caret where the click landed once it's laid out.
        let Some(first) = live::editables(&source).into_iter().find(|editable| {
            block.start <= editable.range.start && editable.range.end <= block.end
        }) else {
            return;
        };
        let caret = first.range.end;
        self.live_open(first, caret..caret, window, cx);
        self.live_editor.update(cx, |editor, cx| editor.conceal(cx));
        self.live_place(press, 20, window, cx);
    }

    /// Once what was opened for a click is laid out, edit it where `press`
    /// landed. Tries for `frames` frames, as the preview parses again first.
    fn live_place(
        &mut self,
        press: Point<Pixels>,
        frames: u8,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let document = cx.entity().downgrade();
        window.on_next_frame(move |window, cx| {
            _ = document.update(cx, |this, cx| {
                let editor = this.live_editor.read(cx);
                let offset = editor.text_bounds().and_then(|_| editor.locate(press));
                match offset {
                    Some(offset) => this.live_open_at(offset, window, cx),
                    None if frames > 0 => this.live_place(press, frames - 1, window, cx),
                    None => {
                        // Never laid out: just show it.
                        let at = this
                            .live_editable
                            .as_ref()
                            .map(|editable| editable.range.end);
                        if let Some(at) = at {
                            this.live_open_at(at, window, cx);
                        }
                    }
                }
            });
        });
    }

    // ---------------------------------------------------------------------
    // Editing

    fn shows_editor(cx: &App) -> bool {
        let settings = AppSettings::get(cx);
        settings.focus_mode || settings.layout.shows_editor()
    }

    fn apply(&mut self, edit: Edit, window: &mut Window, cx: &mut Context<Self>) {
        let selection = edit.selection.clone();
        if self.live_editable.is_some() {
            let text = self.editor.read(cx).value().to_string();
            self.live_push_undo(text, edit.range.start);
            self.live_typing = None;
        }
        self.editor.update(cx, |editor, cx| {
            editor.set_selected_range(edit.range.clone(), cx);
            editor.replace(edit.text, window, cx);
            editor.set_selected_range(edit.selection, cx);
        });
        if self.live_editable.is_some() {
            let source = self.editor.read(cx).value().to_string();
            let editable = live::editable_at(&source, selection.end);
            self.live_open(editable, selection, window, cx);
            self.live_reveal(window, cx);
        }
    }

    /// The document's text and the selection editing applies to: in Live
    /// Preview, the block editor's, placed in the document.
    fn editing(&self, cx: &App) -> (String, Range<usize>) {
        let text = self.editor.read(cx).value().to_string();
        let selection = match &self.live_editable {
            Some(editable) => {
                let selection = self.live_editor.read(cx).selected_range();
                let at = |offset: usize| (editable.range.start + offset).min(text.len());
                at(selection.start)..at(selection.end)
            }
            None => self.editor.read(cx).selected_range(),
        };
        (text, selection)
    }

    /// Run a formatting command on the selection.
    pub fn apply_edit(
        &mut self,
        build: impl FnOnce(&str, Range<usize>) -> Edit,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !Self::shows_editor(cx) && self.live_editable.is_none() {
            return;
        }
        let (text, selection) = self.editing(cx);
        let edit = build(&text, selection);
        self.apply(edit, window, cx);
        if self.live_editable.is_none() {
            self.editor
                .update(cx, |editor, cx| editor.focus(window, cx));
        }
    }

    pub fn inline(&mut self, style: format::Inline, window: &mut Window, cx: &mut Context<Self>) {
        self.apply_edit(
            |text, selection| format::toggle_inline(text, selection, style),
            window,
            cx,
        );
    }

    pub fn block(&mut self, style: format::Block, window: &mut Window, cx: &mut Context<Self>) {
        self.apply_edit(
            |text, selection| format::toggle_block(text, selection, style),
            window,
            cx,
        );
    }

    pub fn tidy_table(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let (text, selection) = self.editing(cx);
        match smart_edit::tidy_table(&text, selection) {
            Some(edit) => self.apply(edit, window, cx),
            None => cx.emit(DocumentEvent::Notify(tr!("table.no_table"))),
        }
    }

    /// Enter, Tab and Shift-Tab in the editor: continue lists, nest items,
    /// move between table cells. Returns whether the key was handled.
    fn smart_key(
        &mut self,
        assist: impl FnOnce(&str, Range<usize>) -> Option<Edit>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let focused = match self.live_editable {
            Some(_) => self.live_editor.focus_handle(cx).is_focused(window),
            None => self.editor.focus_handle(cx).is_focused(window),
        };
        if !focused {
            return false;
        }
        let (text, selection) = self.editing(cx);
        let Some(edit) = assist(&text, selection) else {
            return false;
        };
        self.apply(edit, window, cx);
        true
    }

    /// Paste images as files next to the document, and URLs over selected
    /// text as links. Returns whether the paste was handled.
    fn paste(&mut self, item: &ClipboardItem, window: &mut Window, cx: &mut Context<Self>) -> bool {
        for entry in item.entries() {
            match entry {
                ClipboardEntry::Image(image) => {
                    let bytes = image.bytes.clone();
                    let extension = image.format.extension();
                    self.insert_images(vec![ImageSource::Bytes(bytes, extension)], window, cx);
                    return true;
                }
                ClipboardEntry::ExternalPaths(paths) => {
                    let images: Vec<_> = paths
                        .paths()
                        .iter()
                        .filter(|path| is_image_path(path))
                        .map(|path| ImageSource::File(path.clone()))
                        .collect();
                    if !images.is_empty() {
                        self.insert_images(images, window, cx);
                        return true;
                    }
                }
                ClipboardEntry::String(string) => {
                    let (text, selection) = self.editing(cx);
                    if let Some(edit) = smart_edit::paste_link(&text, selection, string.text()) {
                        self.apply(edit, window, cx);
                        return true;
                    }
                }
            }
        }
        false
    }

    /// Insert dropped image files at the caret.
    pub fn drop_images(&mut self, paths: &[PathBuf], window: &mut Window, cx: &mut Context<Self>) {
        let images = paths
            .iter()
            .filter(|path| is_image_path(path))
            .map(|path| ImageSource::File(path.clone()))
            .collect();
        self.insert_images(images, window, cx);
    }

    /// Store images in the document's image folder (files already beside
    /// the document are linked where they are) and link them at the caret.
    fn insert_images(
        &mut self,
        images: Vec<ImageSource>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(dir) = self.dir() else {
            cx.emit(DocumentEvent::Notify(tr!("image.save_first")));
            return;
        };
        let folder = AppSettings::get(cx).image_folder.clone();
        let stem = self
            .path
            .as_ref()
            .and_then(|path| path.file_stem())
            .map(|stem| stem.to_string_lossy().to_string())
            .unwrap_or_else(|| "image".to_string());
        let mut links = Vec::new();
        for image in images {
            match store_image(&image, &dir, &folder, &stem) {
                Ok((relative, alt)) => links.push((relative, alt)),
                Err(err) => {
                    cx.emit(DocumentEvent::Notify(tr!("image.failed", error = err)));
                }
            }
        }
        if links.is_empty() {
            return;
        }
        let text = self.editor.read(cx).value().to_string();
        let caret = self.editor.read(cx).selected_range();
        let mut markdown = String::new();
        for (ix, (relative, alt)) in links.iter().enumerate() {
            if ix > 0 {
                markdown.push('\n');
            }
            let offset = if ix == 0 { caret.start } else { 0 };
            markdown.push_str(&smart_edit::image_markdown(
                if ix == 0 { &text } else { "" },
                offset,
                relative,
                alt,
            ));
        }
        let end = caret.start + markdown.len();
        self.apply(
            Edit {
                range: caret,
                text: markdown,
                selection: end..end,
            },
            window,
            cx,
        );
        self.editor
            .update(cx, |editor, cx| editor.focus(window, cx));
    }

    // ---------------------------------------------------------------------
    // Navigation

    /// Show the heading a link's `#anchor` names, once the outline is known.
    pub fn reveal_anchor(&mut self, anchor: &str, window: &mut Window, cx: &mut Context<Self>) {
        if self.analysis_task.is_some() {
            self.pending_anchor = Some(anchor.to_string());
            return;
        }
        match crate::links::find_heading(&self.analysis.outline, anchor) {
            Some(ix) => self.reveal_heading(ix, window, cx),
            None => cx.emit(DocumentEvent::Notify(tr!(
                "links.no_heading",
                name = self.name(),
                anchor = anchor
            ))),
        }
    }

    pub fn reveal_heading(&mut self, ix: usize, window: &mut Window, cx: &mut Context<Self>) {
        let Some(heading) = self.analysis.outline.get(ix).cloned() else {
            return;
        };
        if Self::shows_editor(cx) {
            // The editor places the heading exactly; the preview follows it.
            self.set_scroll_driver(ScrollDriver::Editor);
            self.editor.update(cx, |editor, cx| {
                editor.set_cursor_position(
                    gpui_kit::component::input::Position::new(heading.line as u32, 0),
                    window,
                    cx,
                );
            });
            // Revealing the caret scrolls just far enough to show it, often
            // leaving the heading at the bottom edge. Once that frame is laid
            // out, scroll the heading to the top of the editor instead.
            let editor = self.editor.clone();
            window.on_next_frame(move |_, cx| {
                editor.update(cx, |editor, cx| {
                    let Some((caret, _)) = editor.cursor_layout() else {
                        return;
                    };
                    // Caret bounds are laid out before scrolling, so they
                    // are content positions measured from the input's top.
                    let offset = editor.scroll_offset();
                    let target = (editor.input_bounds().top() - caret.top()).min(px(0.));
                    editor.set_scroll_offset(point(offset.x, target), cx);
                });
            });
        }
        if let Some((block, _)) = self.analysis.blocks.block_at_line(heading.line as f32) {
            self.preview.update(cx, |preview, cx| {
                preview.list_state().scroll_to(ListOffset {
                    item_ix: block,
                    offset_in_item: px(0.),
                });
                cx.notify();
            });
        }
    }

    /// The outline entry the caret is in (the last heading above it).
    pub fn current_heading(&self, cx: &App) -> Option<usize> {
        let editor = self.editor.read(cx);
        let line = if Self::shows_editor(cx) {
            editor.cursor_position().line as usize
        } else {
            let top = self.preview.read(cx).list_state().logical_scroll_top();
            self.analysis
                .blocks
                .line_at_block(top.item_ix, 0.)
                .map_or(0, |line| line as usize)
        };
        self.analysis
            .outline
            .iter()
            .rposition(|heading| heading.line <= line)
    }

    // ---------------------------------------------------------------------
    // Scroll sync

    fn set_scroll_driver(&mut self, driver: ScrollDriver) {
        if self.scroll_driver != driver {
            self.scroll_driver = driver;
            // A pending jump belongs to the pane that stopped driving.
            self.editor_scroll_target = None;
        }
    }

    fn syncs_scrolling(&self, cx: &App) -> bool {
        let settings = AppSettings::get(cx);
        settings.scroll_sync && settings.layout == Layout::Split && !settings.focus_mode
    }

    /// Scroll the preview to the block at the top of the editor.
    ///
    /// Runs when the editor scrolls or the document's structure changes. While
    /// the preview drives, it only records where the editor is, so the
    /// editor's catching up is not mistaken for the user scrolling it.
    fn sync_preview(&mut self, force: bool, cx: &mut Context<Self>) {
        if !self.syncs_scrolling(cx) {
            return;
        }
        let editor = self.editor.read(cx);
        let Some(rows) = editor.visible_row_range() else {
            return;
        };
        let offset_y = editor.scroll_offset().y;
        let position = (rows.start, offset_y);
        if self.scroll_driver != ScrollDriver::Editor {
            self.synced_editor_scroll = Some(position);
            return;
        }
        if !force && self.synced_editor_scroll == Some(position) {
            return;
        }
        self.synced_editor_scroll = Some(position);

        let list = self.preview.read(cx).list_state().clone();
        let count = list.item_count();
        self.synced_preview_rows = count;
        if count == 0 {
            return;
        }

        if offset_y >= px(-0.5) {
            list.scroll_to(ListOffset {
                item_ix: 0,
                offset_in_item: px(0.),
            });
        } else if self.analysis.blocks.len() == count
            && let Some((ix, fraction)) = self.analysis.blocks.block_at_line(rows.start as f32)
        {
            // Rows above the scroll top report no bounds, so land on the row
            // first, then measure it for the offset inside.
            list.scroll_to(ListOffset {
                item_ix: ix,
                offset_in_item: px(0.),
            });
            let height = list
                .bounds_for_item(ix)
                .map_or(px(0.), |bounds| bounds.size.height);
            list.scroll_to(ListOffset {
                item_ix: ix,
                offset_in_item: height * fraction,
            });
        } else {
            // The structure is still being analyzed: approximate by position.
            let lines = self.analysis.stats.lines.max(1) as f32;
            let fraction = (rows.start as f32 / lines).clamp(0., 1.);
            let max = list.max_offset_for_scrollbar().y;
            list.set_offset_from_scrollbar(point(px(0.), -(max * fraction)));
        }
        self.synced_preview_scroll = Some(list.logical_scroll_top());
        self.preview.update(cx, |_, cx| cx.notify());
    }

    /// Scroll the editor to the source of the block at the top of the
    /// preview. Runs after every frame the preview paints, so it catches
    /// wheel, trackpad, scrollbar and keyboard scrolling alike.
    fn sync_editor(&mut self, cx: &mut Context<Self>) {
        if !self.syncs_scrolling(cx) || self.scroll_driver != ScrollDriver::Preview {
            return;
        }
        let list = self.preview.read(cx).list_state().clone();
        let top = list.logical_scroll_top();
        let moved = self.synced_preview_scroll.is_none_or(|synced| {
            synced.item_ix != top.item_ix
                || (synced.offset_in_item - top.offset_in_item).abs() > px(0.5)
        });
        if moved {
            self.synced_preview_scroll = Some(top);
            let blocks = &self.analysis.blocks;
            let line = if top.item_ix == 0 && top.offset_in_item <= px(0.5) {
                Some(0.)
            } else if blocks.len() == list.item_count() {
                // The top row is at the scroll top, so its bounds are known.
                let height = list
                    .bounds_for_item(top.item_ix)
                    .map_or(px(0.), |bounds| bounds.size.height);
                let fraction = if height > px(0.) {
                    top.offset_in_item / height
                } else {
                    0.
                };
                blocks.line_at_block(top.item_ix, fraction)
            } else {
                let max = list.max_offset_for_scrollbar().y;
                let scrolled = -list.scroll_px_offset_for_scrollbar().y;
                let fraction = if max > px(0.) { scrolled / max } else { 0. };
                Some(fraction.clamp(0., 1.) * self.analysis.stats.lines as f32)
            };
            self.editor_scroll_target = line.map(|line| EditorScrollTarget { line, attempts: 0 });
        }
        self.scroll_editor_to_target(cx);
    }

    /// Move the editor toward [`Self::editor_scroll_target`]: exactly when
    /// the target line is laid out, by estimate otherwise.
    fn scroll_editor_to_target(&mut self, cx: &mut Context<Self>) {
        let Some(mut target) = self.editor_scroll_target else {
            return;
        };
        let mut landed = false;
        self.editor.update(cx, |editor, cx| {
            let Some(rows) = editor.visible_row_range() else {
                return;
            };
            let text = editor.text();
            let last_line = text.lines_len().saturating_sub(1);
            let line = (target.line.max(0.).floor() as usize).min(last_line);
            let within_line = (target.line - line as f32).clamp(0., 1.);
            let line_range = text.line_start_offset(line)..text.line_end_offset(line);
            let offset = editor.scroll_offset();

            let desired = match (editor.range_to_bounds(&line_range), editor.text_bounds()) {
                (Some(line_bounds), Some(text_bounds)) => {
                    // Content position of the line: measured from the text
                    // origin, which moves with the scroll offset.
                    landed = true;
                    let top = line_bounds.top() - text_bounds.top();
                    -(top + line_bounds.size.height * within_line)
                }
                _ => {
                    // Off screen: estimate from the lines visible now.
                    let visible_lines = rows.len().max(1) as f32;
                    let per_line = editor.input_bounds().size.height / visible_lines;
                    offset.y - per_line * (line as f32 + within_line - rows.start as f32)
                }
            };
            let desired = desired.min(px(0.));
            if (desired - offset.y).abs() > px(0.5) {
                editor.set_scroll_offset(point(offset.x, desired), cx);
            }
        });
        target.attempts += 1;
        self.editor_scroll_target =
            (!landed && target.attempts < MAX_EDITOR_SCROLL_ATTEMPTS).then_some(target);
    }

    // ---------------------------------------------------------------------
    // Rendering

    fn render_editor(&self, window: &Window, cx: &mut Context<Self>) -> impl IntoElement {
        let document = cx.weak_entity();
        let inset = column_inset(self.pane_width(self.editor_width, window, cx), cx);
        let focus_mode = AppSettings::get(cx).focus_mode;
        let (menu_document, paste_document) = (document.clone(), document.clone());
        div()
            .id("editor-pane")
            .size_full()
            .bg(cx.theme().background)
            .font_family(cx.theme().mono_font_family.clone())
            // The margins beside the text column belong to the editor too:
            // the editor handles the wheel over its text, this handles the
            // rest so the whole pane scrolls.
            .on_mouse_move(cx.listener(|this, _: &MouseMoveEvent, _, _| {
                this.set_scroll_driver(ScrollDriver::Editor)
            }))
            .capture_key_down(cx.listener(|this, _: &KeyDownEvent, _, _| {
                this.set_scroll_driver(ScrollDriver::Editor)
            }))
            .capture_action(cx.listener(|this, action: &Enter, window, cx| {
                if !action.secondary
                    && !action.shift
                    && this.smart_key(smart_edit::enter, window, cx)
                {
                    cx.stop_propagation();
                }
            }))
            .capture_action(cx.listener(|this, _: &IndentInline, window, cx| {
                let handled = this.smart_key(
                    |text, selection| {
                        smart_edit::table_tab(text, selection.clone(), false)
                            .or_else(|| smart_edit::indent(text, selection))
                    },
                    window,
                    cx,
                );
                if handled {
                    cx.stop_propagation();
                }
            }))
            .capture_action(cx.listener(|this, _: &OutdentInline, window, cx| {
                let handled = this.smart_key(
                    |text, selection| {
                        smart_edit::table_tab(text, selection.clone(), true)
                            .or_else(|| smart_edit::outdent(text, selection))
                    },
                    window,
                    cx,
                );
                if handled {
                    cx.stop_propagation();
                }
            }))
            .on_scroll(cx.listener(|this, event: &ScrollEvent, window, cx| {
                this.set_scroll_driver(ScrollDriver::Editor);
                this.editor.update(cx, |editor, cx| {
                    let line_height = editor.line_height().unwrap_or(window.line_height());
                    let delta = event.delta.pixel_delta(line_height);
                    let offset = editor.scroll_offset();
                    editor.set_scroll_offset(point(offset.x, offset.y + delta.y), cx);
                });
            }))
            .child(
                Editor::new(&self.editor)
                    .h_full()
                    .text_size(rems(if focus_mode { 1. } else { 0.875 }))
                    .line_height(rems(if focus_mode { 1.75 } else { 1.5 }))
                    .border_0()
                    .rounded_none()
                    .pl(inset)
                    .pr(inset)
                    .pt(if focus_mode { rems(4.) } else { rems(1.) })
                    .aria_label(tr!("editor.aria"))
                    .context_menu(move |menu, _, cx| {
                        menu_document
                            .read_with(cx, |this, cx| this.context_menu(NativeMenu::new(), cx))
                            .unwrap_or(menu)
                    })
                    .on_paste(move |item, window, cx| {
                        paste_document
                            .update(cx, |this, cx| this.paste(item, window, cx))
                            .unwrap_or(false)
                    }),
            )
            .on_prepaint(move |bounds, _, cx| {
                // Notifying mid-frame can be lost; update once the frame is done.
                cx.defer(move |cx| {
                    _ = document.update(cx, |this, cx| {
                        if (this.editor_width - bounds.size.width).abs() >= px(1.) {
                            this.editor_width = bounds.size.width;
                            cx.notify();
                        }
                    });
                });
            })
    }

    fn render_preview(&self, window: &Window, cx: &mut Context<Self>) -> impl IntoElement {
        let document = cx.weak_entity();
        let base_dir = self.dir().map(Arc::<Path>::from);
        self.preview_env.set_base_dir(base_dir.clone());
        let pane_width = self.pane_width(self.preview_width, window, cx);
        let inset = column_inset(pane_width, cx);
        crate::html_inline::set_column_width(f32::from(pane_width - inset * 2.));
        let is_empty = self.source.trim().is_empty();

        div()
            .id("preview-pane")
            .size_full()
            .relative()
            .bg(cx.theme().background)
            // Let the margins beside the text column scroll the preview; the
            // list scrolls itself when the pointer is over its viewport.
            .on_mouse_move(cx.listener(|this, _: &MouseMoveEvent, _, _| {
                this.set_scroll_driver(ScrollDriver::Preview)
            }))
            .capture_key_down(cx.listener(|this, _: &KeyDownEvent, _, _| {
                this.set_scroll_driver(ScrollDriver::Preview)
            }))
            .on_scroll(cx.listener(|this, event: &ScrollEvent, window, cx| {
                this.set_scroll_driver(ScrollDriver::Preview);
                let list = this.preview.read(cx).list_state().clone();
                if list.viewport_bounds().contains(&event.position) {
                    return;
                }
                let delta = event.delta.pixel_delta(window.line_height());
                list.scroll_by(-delta.y);
                this.preview.update(cx, |_, cx| cx.notify());
            }))
            .child(
                TextView::new(&self.preview)
                    .size_full()
                    .scrollable(true)
                    .selectable(true)
                    .markdown_extensions(self.markdown_extensions.clone())
                    .pl(inset)
                    .pr(inset)
                    .py_8()
                    .image_source(move |url| images::resolve(url, base_dir.as_deref()))
                    .code_block_actions(|code_block, _, _| {
                        Clipboard::new("copy-code").value(code_block.code())
                    })
                    .on_link_click(crate::links::on_click),
            )
            .when(is_empty, |this| {
                this.child(
                    v_flex()
                        .absolute()
                        .inset_0()
                        .items_center()
                        .justify_center()
                        .gap_1()
                        .text_sm()
                        .text_color(cx.theme().muted_foreground)
                        .child(
                            div()
                                .font_weight(gpui_kit::FontWeight::MEDIUM)
                                .text_color(cx.theme().foreground)
                                .child(tr!("preview.empty_title")),
                        )
                        .child(tr!("preview.empty_body")),
                )
            })
            .on_prepaint(move |bounds, _, cx| {
                // Notifying mid-frame can be lost; update once the frame is done.
                cx.defer(move |cx| {
                    _ = document.update(cx, |this, cx| {
                        if (this.preview_width - bounds.size.width).abs() >= px(1.) {
                            this.preview_width = bounds.size.width;
                            cx.notify();
                        }
                        this.sync_editor(cx);
                    });
                });
            })
    }

    /// Live Preview: the preview, editing in place. Keys at the edges of the
    /// block being edited move between blocks, and clicks open the block
    /// clicked.
    fn render_live(&self, window: &Window, cx: &mut Context<Self>) -> impl IntoElement {
        let content = if self.source.trim().is_empty() {
            // No blocks for the editor to stand in for.
            let inset = column_inset(self.pane_width(self.preview_width, window, cx), cx);
            div()
                .size_full()
                .bg(cx.theme().background)
                .pl(inset)
                .pr(inset)
                .py_8()
                .child(self.live_editor.clone())
                .into_any_element()
        } else {
            self.render_preview(window, cx).into_any_element()
        };
        div()
            .id("live-pane")
            .size_full()
            .capture_action(cx.listener(|this, _: &MoveUp, window, cx| {
                if this.live_move(live::Direction::Up, window, cx) {
                    cx.stop_propagation();
                }
            }))
            .capture_action(cx.listener(|this, _: &MoveDown, window, cx| {
                if this.live_move(live::Direction::Down, window, cx) {
                    cx.stop_propagation();
                }
            }))
            .capture_action(cx.listener(|this, _: &MoveLeft, window, cx| {
                if this.live_move(live::Direction::Left, window, cx) {
                    cx.stop_propagation();
                }
            }))
            .capture_action(cx.listener(|this, _: &MoveRight, window, cx| {
                if this.live_move(live::Direction::Right, window, cx) {
                    cx.stop_propagation();
                }
            }))
            .capture_action(cx.listener(|this, _: &MoveToStart, window, cx| {
                if this.live_document_edge(false, window, cx) {
                    cx.stop_propagation();
                }
            }))
            .capture_action(cx.listener(|this, _: &MoveToEnd, window, cx| {
                if this.live_document_edge(true, window, cx) {
                    cx.stop_propagation();
                }
            }))
            .capture_action(cx.listener(|this, _: &IndentInline, window, cx| {
                // A list item nests as a whole, from any of its lines.
                let item = this.live_item_line(cx);
                let handled = this.smart_key(
                    |text, selection| {
                        let lines = item.unwrap_or(selection.start)..selection.end;
                        smart_edit::table_tab(text, selection.clone(), false)
                            .or_else(|| smart_edit::indent(text, lines))
                    },
                    window,
                    cx,
                );
                if handled {
                    cx.stop_propagation();
                }
            }))
            .capture_action(cx.listener(|this, _: &OutdentInline, window, cx| {
                let item = this.live_item_line(cx);
                let handled = this.smart_key(
                    |text, selection| {
                        let lines = item.unwrap_or(selection.start)..selection.end;
                        smart_edit::table_tab(text, selection.clone(), true)
                            .or_else(|| smart_edit::outdent(text, lines))
                    },
                    window,
                    cx,
                );
                if handled {
                    cx.stop_propagation();
                }
            }))
            .capture_action(cx.listener(|this, _: &Backspace, window, cx| {
                if this.live_join(true, window, cx) {
                    cx.stop_propagation();
                }
            }))
            .capture_action(cx.listener(|this, _: &Delete, window, cx| {
                if this.live_join(false, window, cx) {
                    cx.stop_propagation();
                }
            }))
            .capture_action(cx.listener(|this, _: &Undo, window, cx| {
                if this.live_history(false, window, cx) {
                    cx.stop_propagation();
                }
            }))
            .capture_action(cx.listener(|this, _: &Redo, window, cx| {
                if this.live_history(true, window, cx) {
                    cx.stop_propagation();
                }
            }))
            .capture_action(cx.listener(|this, action: &Enter, window, cx| {
                if !action.secondary && !action.shift && this.live_enter(window, cx) {
                    cx.stop_propagation();
                }
            }))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, event: &MouseDownEvent, _, _| {
                    this.live_press = Some(event.position);
                }),
            )
            .capture_any_mouse_up(cx.listener(|_, event: &MouseUpEvent, window, cx| {
                if event.button != MouseButton::Left {
                    return;
                }
                // After the preview has placed its selection and noted any
                // link clicked (which stops the event short of a listener
                // here), but before the link is followed.
                let document = cx.entity().downgrade();
                window.defer(cx, move |window, cx| {
                    _ = document.update(cx, |this, cx| this.live_click(window, cx));
                });
            }))
            .child(content)
    }

    /// A pane fills the view unless the editor and preview share it, in
    /// which case its last measured width is used.
    fn pane_width(&self, measured: Pixels, window: &Window, cx: &App) -> Pixels {
        let settings = AppSettings::get(cx);
        match settings.layout {
            Layout::Split if !settings.focus_mode => measured,
            _ if measured > px(0.) => measured,
            _ => window.viewport_size().width,
        }
    }
}

impl Render for DocumentView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        // Shown in Live Preview (newly opened, or the layout just chosen):
        // open the block at the caret.
        if Self::is_live(cx) && self.live_editable.is_none() {
            let document = cx.entity();
            window.defer(cx, move |window, cx| {
                document.update(cx, |this, cx| {
                    if Self::is_live(cx) && this.live_editable.is_none() {
                        let caret = this.editor.read(cx).cursor();
                        this.live_open_at(caret, window, cx);
                    }
                });
            });
        }
        if self.analysis_task.is_none()
            && let Some(anchor) = self.pending_anchor.take()
        {
            let document = cx.entity();
            window.defer(cx, move |window, cx| {
                document.update(cx, |this, cx| this.reveal_anchor(&anchor, window, cx));
            });
        }
        let settings = AppSettings::get(cx);
        let layout = if settings.focus_mode {
            Layout::Editor
        } else {
            settings.layout
        };
        match layout {
            Layout::Editor => self.render_editor(window, cx).into_any_element(),
            Layout::Preview => self.render_preview(window, cx).into_any_element(),
            Layout::Live => self.render_live(window, cx).into_any_element(),
            Layout::Split => h_resizable("document-split")
                .child(
                    resizable_panel()
                        .size_range(rems(16.).to_pixels(window.rem_size())..Pixels::MAX)
                        .child(self.render_editor(window, cx)),
                )
                .child(
                    resizable_panel()
                        .size_range(rems(16.).to_pixels(window.rem_size())..Pixels::MAX)
                        .child(self.render_preview(window, cx)),
                )
                .into_any_element(),
        }
    }
}

/// An image to add to the document.
enum ImageSource {
    /// Pasted image data, with its file extension.
    Bytes(Vec<u8>, &'static str),
    File(PathBuf),
}

fn is_image_path(path: &Path) -> bool {
    path.extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| {
            matches!(
                ext.to_ascii_lowercase().as_str(),
                "png" | "jpg" | "jpeg" | "gif" | "webp" | "svg" | "bmp"
            )
        })
}

/// Put `image` where the document can link it, returning the link path
/// (relative to `dir`) and alt text. Files already inside `dir` stay put.
fn store_image(
    image: &ImageSource,
    dir: &Path,
    folder: &str,
    stem: &str,
) -> std::io::Result<(String, String)> {
    if let ImageSource::File(path) = image
        && let Ok(relative) = path.strip_prefix(dir)
    {
        let alt = path
            .file_stem()
            .map(|stem| stem.to_string_lossy().to_string())
            .unwrap_or_default();
        return Ok((link_path(relative), alt));
    }
    let target_dir = dir.join(folder);
    std::fs::create_dir_all(&target_dir)?;
    let (name, extension) = match image {
        ImageSource::Bytes(_, extension) => {
            let now = chrono_like_timestamp();
            (format!("{stem}-{now}"), extension.to_string())
        }
        ImageSource::File(path) => (
            path.file_stem()
                .map(|stem| stem.to_string_lossy().to_string())
                .unwrap_or_else(|| "image".to_string()),
            path.extension()
                .map(|ext| ext.to_string_lossy().to_lowercase())
                .unwrap_or_else(|| "png".to_string()),
        ),
    };
    let name: String = name
        .chars()
        .map(|ch| {
            if ch.is_whitespace() || "/\\:*?\"<>|".contains(ch) {
                '-'
            } else {
                ch
            }
        })
        .collect();
    // Never overwrite: number the name until it is free.
    let mut target = target_dir.join(format!("{name}.{extension}"));
    let mut counter = 2;
    while target.exists() {
        target = target_dir.join(format!("{name}-{counter}.{extension}"));
        counter += 1;
    }
    match image {
        ImageSource::Bytes(bytes, _) => std::fs::write(&target, bytes)?,
        ImageSource::File(path) => {
            std::fs::copy(path, &target)?;
        }
    }
    let relative = link_path(target.strip_prefix(dir).unwrap_or(&target));
    // Pasted images have no name worth describing them by.
    let alt = match image {
        ImageSource::Bytes(..) => "image".to_string(),
        ImageSource::File(_) => name,
    };
    Ok((relative, alt))
}

/// `path` as a Markdown link, which separates folders with `/` on every
/// system (Windows paths use `\\`).
fn link_path(path: &Path) -> String {
    path.components()
        .map(|component| component.as_os_str().to_string_lossy())
        .collect::<Vec<_>>()
        .join("/")
}

/// `YYYYMMDD-HHMMSS` in UTC, for naming pasted images.
fn chrono_like_timestamp() -> String {
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_secs());
    let (days, rest) = (secs / 86_400, secs % 86_400);
    // Civil date from days since 1970 (Howard Hinnant's algorithm).
    let z = days as i64 + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    format!(
        "{year:04}{month:02}{day:02}-{:02}{:02}{:02}",
        rest / 3_600,
        rest % 3_600 / 60,
        rest % 60
    )
}

/// The paragraph (run of non-blank lines) around `offset`.
fn paragraph_at(text: &str, offset: usize) -> Range<usize> {
    let offset = floor_char_boundary(text, offset);
    let mut start = text[..offset].rfind('\n').map_or(0, |ix| ix + 1);
    while start > 0 {
        let previous = text[..start - 1].rfind('\n').map_or(0, |ix| ix + 1);
        if text[previous..start - 1].trim().is_empty() {
            break;
        }
        start = previous;
    }
    let mut end = text[offset..]
        .find('\n')
        .map_or(text.len(), |ix| offset + ix);
    while end < text.len() {
        let next_end = text[end + 1..]
            .find('\n')
            .map_or(text.len(), |ix| end + 1 + ix);
        if text[end + 1..next_end].trim().is_empty() {
            break;
        }
        end = next_end;
    }
    start..end
}

fn floor_char_boundary(text: &str, offset: usize) -> usize {
    let mut offset = offset.min(text.len());
    while !text.is_char_boundary(offset) {
        offset -= 1;
    }
    offset
}

/// Horizontal inset that keeps text within a readable column, centered in a
/// pane of `width`, but never tighter than the standard pane padding.
fn column_inset(width: Pixels, cx: &App) -> Pixels {
    let rem = cx.theme().font_size;
    let min = rem * 1.5;
    let column = rem * READABLE_WIDTH_REMS;
    ((width - column) / 2.).max(min)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_the_paragraph_around_the_caret() {
        let text = "one\n\ntwo\nlines\n\nthree";
        assert_eq!(&text[paragraph_at(text, 6)], "two\nlines");
        assert_eq!(&text[paragraph_at(text, 0)], "one");
        assert_eq!(&text[paragraph_at(text, text.len())], "three");
    }

    #[test]
    fn links_use_forward_slashes() {
        let path = Path::new("assets").join("shots").join("a b.png");
        assert_eq!(link_path(&path), "assets/shots/a b.png");
    }

    #[test]
    fn stores_images_without_overwriting() {
        let dir = std::env::temp_dir().join(format!("malgel-images-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let bytes = ImageSource::Bytes(vec![1, 2, 3], "png");
        let (first, _) = store_image(&bytes, &dir, "assets", "My notes").unwrap();
        assert!(
            first.starts_with("assets/My-notes-") && first.ends_with(".png"),
            "{first}"
        );
        let outside = std::env::temp_dir().join(format!("malgel-pic-{}.png", std::process::id()));
        std::fs::write(&outside, [0]).unwrap();
        let (copied, alt) =
            store_image(&ImageSource::File(outside.clone()), &dir, "assets", "x").unwrap();
        assert!(copied.starts_with("assets/malgel-pic-"));
        assert!(alt.starts_with("malgel-pic-"));
        let (again, _) =
            store_image(&ImageSource::File(outside.clone()), &dir, "assets", "x").unwrap();
        assert_ne!(copied, again);
        // A file already next to the document is linked in place.
        let (linked, _) =
            store_image(&ImageSource::File(dir.join(&copied)), &dir, "assets", "x").unwrap();
        assert_eq!(linked, copied);
        let _ = std::fs::remove_file(outside);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn formats_timestamps() {
        let stamp = chrono_like_timestamp();
        assert_eq!(stamp.len(), 15);
        assert!(stamp.starts_with("20"));
    }
}
