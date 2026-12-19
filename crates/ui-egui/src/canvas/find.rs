use super::{Align2, Color32, CornerRadius, DocView, HashSet, Range, Rect, Stroke, Tokens, icons, theme, vec2, widgets};

/// At most this many matches a search keeps. A broad query ("a", a common word) can match every
/// glyph of a large document; the list is drawn from every frame and pins matched pages' text,
/// so it is capped and the cap is reported ([`Find::truncated`]) instead of growing without end.
pub const MAX_FIND_MATCHES: usize = 10_000;

/// The find bar (⌘F): query, matches across the document, current match.
#[derive(Default)]
pub struct Find {
    pub query: String,
    /// (page, glyph range) in document order.
    pub matches: Vec<(usize, Range<usize>)>,
    pub current: Option<usize>,
    /// The page a search started from while its match is picked automatically: a text layer
    /// that arrives out of order can still supply an earlier match, and the automatic choice
    /// follows this page. Cleared when the user picks a match or moves the view themselves.
    pub auto_from: Option<usize>,
    /// The page the automatic choice last put the view on (the search's starting page until it
    /// chose anything). Compared with the viewed page, it tells an automatic scroll from one
    /// the reader made themselves; `None` with `auto_from` once the choice is the user's.
    pub auto_page: Option<usize>,
    /// The reader ended automatic following (by navigating, scrolling, or picking a match).
    /// This is distinct from a search that never followed: a late match must be listed without
    /// being revealed by scrolling, even when the reader moved before the first match arrived.
    pub follow_ended: bool,
    pub focus: bool,
    pub case_query: String,
    /// Find options (Acrobat's: case-sensitive, whole words only).
    pub case_sensitive: bool,
    pub whole_words: bool,
    /// Shown in the Search panel (Advanced Search) instead of the find bar.
    pub in_panel: bool,
    /// Pages already searched for this query: read and matched, or known to have no readable
    /// text. Their text may be let go after scanning (the text cache is bounded), and must not
    /// be extracted again just because the find bar still holds the query. It is also how far
    /// the search has got: the cache shrinks again while the search runs.
    pub scanned: HashSet<usize>,
    /// A current match that should survive a document-wide text invalidation, until the search
    /// has re-read enough pages to resolve it again.
    pub restore: Option<(usize, Range<usize>)>,
    /// The search found more than [`MAX_FIND_MATCHES`] matches: these are the first of them in
    /// document order, and the counts say so.
    pub truncated: bool,
}

/// What a text layer arriving after a search began may do with the automatic choice.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Follow {
    /// The reader has not moved the view since the automatic choice: it may follow `from`.
    Active(usize),
    /// The reader navigated, scrolled or picked a match, so no automatic choice may reveal.
    Ended,
    /// No automatic choice is being followed (the search has not started, or the reader chose).
    Never,
}

impl Find {
    /// The first match at or after `page`, or the first match when none follows (the search
    /// wraps round the document).
    pub(super) fn first_at_or_after(&self, page: usize) -> Option<usize> {
        self.matches.iter().position(|(p, _)| *p >= page).or_else(|| (!self.matches.is_empty()).then_some(0))
    }

    /// How a text layer arriving now relates to the automatic choice. Once the reader has moved
    /// the view (page box, Pages panel, outline, view history or any scrolling), automatic
    /// following ends: a later layer must not pull them back to an anchor-derived match.
    /// `Ended` is deliberately distinct from `Never`, so a first match arriving after that move
    /// is not revealed by a flash meant only for a search that is still following.
    pub(super) fn follow_page(&mut self, viewed: usize) -> Follow {
        if self.follow_ended {
            return Follow::Ended;
        }
        match (self.auto_from, self.auto_page) {
            (Some(from), Some(page)) if page == viewed => Follow::Active(from),
            (Some(_), _) | (_, Some(_)) => {
                self.stop_following();
                Follow::Ended
            }
            (None, None) => Follow::Never,
        }
    }

    /// Ends automatic following: the selected match is now the user's choice to keep.
    fn stop_following(&mut self) {
        self.auto_from = None;
        self.auto_page = None;
        self.follow_ended = true;
    }

    /// The selection after a page's matches were replaced (its text was read again) or dropped
    /// (its extraction failed). An automatic choice follows the page the search started from; a
    /// remembered match keeps the reader's place until its own page is read again; otherwise the
    /// reader's choice keeps its identity. Only an arriving text layer may reveal the automatic
    /// choice (`reveal`); a failure leaves the view exactly where it is. The return is the page
    /// to reveal, `None` for none.
    pub(super) fn reselect(
        &mut self,
        page_count: usize,
        viewed: usize,
        previous: Option<(usize, Range<usize>)>,
        follow: Follow,
        reveal: bool,
    ) -> Option<usize> {
        if let Follow::Active(from) = follow {
            // The anchor rules while the choice is automatic: there is no choice of the reader's
            // to remember, and a failure never moves the view.
            self.restore = None;
            self.current = self.first_at_or_after(from);
            if reveal {
                let selected = self.current.and_then(|i| self.matches.get(i).cloned());
                // Follow a changed automatic choice; the view is still where the last one left it.
                if selected != previous
                    && let Some((p, _)) = selected
                {
                    self.auto_page = Some(p);
                    return Some(p);
                }
            }
            return None;
        }
        if let Some((page, _)) = self.restore {
            // The remembered match settles when its own page is read again (the replacement
            // text is then final) or has left the document; once every page has been read again
            // it settles too. Until then the selection keeps the reader's place.
            let settled = page >= page_count || self.scanned.contains(&page) || self.scanned.len() >= page_count;
            if !settled {
                return None;
            }
            self.restore = None;
        }
        // A match the user picked keeps its identity, exactly as before automatic following.
        // When it is gone (or none was picked), the first match at or after the viewed page is
        // selected for the panel, but the view stays put: `Ended` and `Never` have no automatic
        // choice to reveal, and a reader who moved before the first layer arrived must not be
        // pulled back by that late match.
        let preserved = previous.as_ref().and_then(|k| self.matches.iter().position(|m| m == k));
        self.current = preserved.or_else(|| self.first_at_or_after(viewed));
        None
    }
}

impl DocView {
    /// Open the find bar (or focus it if already open).
    pub fn open_find(&mut self) {
        let f = self.find.get_or_insert_with(Find::default);
        f.focus = true;
    }

    /// Re-run the search on all pages whose text is known (after the query changed).
    pub fn rerun_find(&mut self) {
        let Some(f) = self.find.as_mut() else { return };
        f.case_query = f.query.clone();
        f.matches.clear();
        f.current = None;
        f.truncated = false;
        f.scanned.clear();
        f.restore = None;
        // Refining the query keeps the page the reader started searching from, even when an
        // automatic choice has already scrolled them to a match. Only a view the reader moved
        // themselves re-anchors the search on the page now shown.
        let from = match (f.auto_from, f.auto_page) {
            (Some(from), Some(page)) if !f.follow_ended && page == self.current => from,
            _ => self.current,
        };
        f.auto_from = Some(from);
        f.auto_page = Some(self.current);
        f.follow_ended = false;
        if f.case_query.trim().is_empty() {
            return;
        }
        let mut pages: Vec<usize> = self.texts.keys().copied().collect();
        pages.sort();
        for &p in &pages {
            if let Some(text) = self.texts.get(&p) {
                let mut found = text.find_opts(&f.case_query, f.case_sensitive, f.whole_words);
                found.sort_by_key(|r| r.start);
                for r in found {
                    if f.matches.len() >= MAX_FIND_MATCHES {
                        // The first matches in document order are the ones kept; the count
                        // says there are more.
                        f.truncated = true;
                        break;
                    }
                    f.matches.push((p, r));
                }
            }
        }
        // Every page with text was searched, and every page known to have none counts as
        // searched too: `scanned` is how far the search has got, and keeps the pages from being
        // read again just because their text is let go later.
        f.scanned.extend(self.texts.keys().copied());
        f.scanned.extend(self.text_failed.iter().copied());
        // First match at or after the page the search started from.
        if let Some(i) = f.first_at_or_after(from)
            && let Some(&(p, _)) = f.matches.get(i)
        {
            f.current = Some(i);
            f.auto_page = Some(p);
            self.flash_match(p);
        }
    }

    pub(super) fn refresh_find_page(&mut self, page: usize) {
        let page_count = self.page_count;
        let (Some(f), Some(text)) = (self.find.as_mut(), self.texts.get(&page)) else { return };
        // The page has been searched for this query (or read and found to have no text): it is
        // progress, and must not be extracted again just because its text is let go later.
        f.scanned.insert(page);
        if f.case_query.trim().is_empty() {
            return;
        }
        // A remembered match survives a document-wide text invalidation; until the re-read text
        // resolves it again, the selection stays where the reader left it.
        let previous = f.restore.clone().or_else(|| f.current.and_then(|c| f.matches.get(c).cloned()));
        // An automatic choice follows the page it was anchored on, so a page whose text
        // arrives late can still supply an earlier match. Once the reader has moved the view,
        // this arrival must not pull them back; the choice then becomes theirs to keep.
        let follow = f.follow_page(self.current);
        f.matches.retain(|(p, _)| *p != page);
        let mut page_matches: Vec<_> = text.find_opts(&f.case_query, f.case_sensitive, f.whole_words).into_iter().map(|r| (page, r)).collect();
        page_matches.sort_by_key(|(_, r)| r.start);
        if page_matches.len() > MAX_FIND_MATCHES {
            // The first matches in document order are the ones kept; the count says there are more.
            page_matches.truncate(MAX_FIND_MATCHES);
            f.truncated = true;
        }
        // `matches` is ordered by (page, start); a page's new matches belong in one place.
        let at = f.matches.partition_point(|(p, _)| *p < page);
        f.matches.splice(at..at, page_matches);
        if f.matches.len() > MAX_FIND_MATCHES {
            // The first matches in document order stay; the count says there are more.
            f.truncated = true;
            f.matches.truncate(MAX_FIND_MATCHES);
        }
        if let Some(p) = f.reselect(page_count, self.current, previous, follow, true) {
            self.flash_match(p);
        }
    }

    /// `page`'s text is gone or changed: its matches are dropped, and the page is searched again
    /// when its new text is read (or counted as searched when it has none). `current` follows the
    /// match it pointed at, as long as that one is still listed.
    pub(super) fn drop_find_page(&mut self, page: usize) {
        let Some(f) = self.find.as_mut() else { return };
        let previous_current = f.current;
        let current_key = f.restore.clone().or_else(|| f.current.and_then(|c| f.matches.get(c).cloned()));
        f.matches.retain(|(p, _)| *p != page);
        if let Some(k) = current_key {
            // Keep the user's index while the page's text is re-read. The identity is restored
            // to its final position once the replacement text arrives.
            f.restore = Some(k);
            f.current = previous_current;
        } else if !f.matches.is_empty() {
            let cur = self.current;
            f.current = Some(f.matches.iter().position(|(p, _)| *p >= cur).unwrap_or(0));
        }
    }

    /// Go to match `i` (the Search panel's results).
    pub fn go_to_match(&mut self, i: usize) {
        let Some(f) = self.find.as_mut() else { return };
        let Some(&(p, _)) = f.matches.get(i) else { return };
        f.current = Some(i);
        f.stop_following();
        self.go_to_page(p);
        self.goto_point = None;
        self.flash_match(p);
    }

    /// Move to the next/previous match.
    pub fn find_step(&mut self, forward: bool) {
        let Some(f) = self.find.as_mut() else { return };
        if f.matches.is_empty() {
            return;
        }
        let n = f.matches.len();
        let c = f.current.unwrap_or(0);
        let next = if forward { (c + 1) % n } else { (c + n - 1) % n };
        f.current = Some(next);
        f.stop_following();
        let p = f.matches[next].0;
        // Only explicit search navigation joins history; background refresh uses flash_match alone.
        self.go_to_page(p);
        self.goto_point = None;
        self.flash_match(p);
    }

    fn flash_match(&mut self, page: usize) {
        let frac = self
            .find
            .as_ref()
            .and_then(|f| f.current.and_then(|c| f.matches.get(c)))
            .and_then(|(p, r)| self.texts.get(p).and_then(|t| t.glyphs.get(r.start)).map(|g| g.rect[1]))
            .zip(self.page_heights.get(page).copied())
            .map(|(y, h)| ((y - 60.0) / h).clamp(0.0, 1.0))
            .unwrap_or(0.0);
        self.goto = Some((page, frac));
        self.current = page;
        self.reset_coarse_state();
    }

    /// Ends automatic search following after the reader navigated or scrolled the view. A
    /// programmatic search flash never comes through here; it sets `goto` and `current` directly
    /// so that its own scroll cannot be mistaken for the reader's.
    pub(super) fn end_find_following(&mut self) {
        if let Some(f) = self.find.as_mut() {
            f.stop_following();
        }
    }
}

/// Acrobat-style floating find bar at the top-right of the document area.
pub(super) fn find_bar(view: &mut DocView, pages: usize, area: Rect, ui: &mut egui::Ui, t: &Tokens) {
    let Some(find) = view.find.as_mut() else { return };
    // The Search panel shows this search.
    if find.in_panel {
        return;
    }
    let mut close = false;
    let mut step: Option<bool> = None;
    // How far the search has got, from what it has scanned: the text cache is bounded and gives
    // pages up again while the search goes on.
    let searched = find.scanned.len();
    egui::Area::new(egui::Id::unique("find-bar"))
        .order(egui::Order::Middle)
        .pivot(Align2::RIGHT_TOP)
        .fixed_pos(area.right_top() + vec2(-18.0, 12.0))
        .show(ui.ctx(), |ui| {
            egui::Frame::NONE
                .fill(t.card)
                .stroke(Stroke::new(1.0, t.border))
                .corner_radius(CornerRadius::same(10))
                .shadow(egui::Shadow { offset: [0, 4], blur: 16, spread: 0, color: Color32::from_black_alpha(if t.dark() { 90 } else { 30 }) })
                .inner_margin(egui::Margin::symmetric(10, 6))
                .show(ui, |ui| {
                    ui.horizontal(|ui| {
                        ui.add(icons::image("search", 16.0, t.text_muted));
                        let edit = egui::TextEdit::singleline(&mut find.query)
                            .id(egui::Id::unique("find-input"))
                            .hint_text(tl!("Find text"))
                            .desired_width(220.0)
                            .frame(egui::Frame::NONE);
                        let r = ui.add(edit).accessible_name(tl!("Find text"));
                        if find.focus {
                            r.request_focus();
                            find.focus = false;
                        }
                        if r.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)) {
                            step = Some(!ui.input(|i| i.modifiers.shift));
                            r.request_focus();
                        }
                        if r.has_focus() && ui.input(|i| i.key_pressed(egui::Key::Escape)) {
                            close = true;
                        }
                        let status = if find.query.trim().is_empty() {
                            String::new()
                        } else if find.matches.is_empty() {
                            if searched < pages {
                                crate::i18n::fmt(tl!("Searching… {s}/{p}"), &[("s", &searched.to_string()), ("p", &pages.to_string())])
                            } else {
                                tl!("No matches").to_string()
                            }
                        } else {
                            // "+" while the search is still going and where it kept fewer matches
                            // than it found: the count is what is listed, not all there is.
                            let more = if searched < pages || find.truncated { "+" } else { "" };
                            crate::i18n::fmt(
                                tl!("{c} of {n}{more}"),
                                &[
                                    ("c", &find.current.map(|c| c + 1).unwrap_or(0).to_string()),
                                    ("n", &find.matches.len().to_string()),
                                    ("more", more),
                                ],
                            )
                        };
                        ui.label(egui::RichText::new(status).font(theme::regular(12.0)).color(t.text_muted));
                        let tip = crate::commands::key_tip(ui.ctx(), tl!("Previous ({key})"), crate::commands::FIND_PREV);
                        if icons::button(ui, "chevron-up", 26.0, false, &tip).clicked() {
                            step = Some(false);
                        }
                        let tip = crate::commands::key_tip(ui.ctx(), tl!("Next ({key})"), crate::commands::FIND_NEXT);
                        if icons::button(ui, "chevron-down", 26.0, false, &tip).clicked() {
                            step = Some(true);
                        }
                        let opts = icons::button(ui, "settings-2", 26.0, find.case_sensitive || find.whole_words, tl!("Find options"));
                        egui::Popup::menu(&opts).show(|ui| {
                            let a = ui.add(widgets::checkbox(&mut find.whole_words, tl!("Whole words only"))).changed();
                            let b = ui.add(widgets::checkbox(&mut find.case_sensitive, tl!("Case-sensitive"))).changed();
                            if a || b {
                                // Search again with the new options.
                                find.case_query.clear();
                            }
                        });
                        if icons::button(ui, "x", 26.0, false, tl!("Close (Esc)")).clicked() {
                            close = true;
                        }
                    });
                });
        });
    if close {
        view.find = None;
        return;
    }
    if find.query != find.case_query {
        view.rerun_find();
    }
    if let Some(forward) = step {
        view.find_step(forward);
    }
}
