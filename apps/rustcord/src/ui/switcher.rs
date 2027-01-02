//! The Quick Switcher (Ctrl+K), as Discord web's QuickSwitcherStore fills
//! it: with nothing typed, your previous channels, drafts, mentions and the
//! open server's unread channels; `@`, `#`, `!` and `*` first search only
//! users, text channels, voice channels or servers.

use super::paint_avatar;
use crate::app::RustCord;
use crate::store::ChannelRow;
use crate::style::{bold_font, icon, icon_font};
use discord::model::{channel_kind, Id};
use eframe::egui::{self, pos2, vec2, Align2, Color32, FontId, Frame, Key, Rect, RichText, Sense, TextEdit};

/// Where the quick switcher keeps its highlighted result.
const SWITCHER_SEL: &str = "switcher_sel";
/// Channels remembered for "Previous Channels" (Discord keeps 8).
pub const HISTORY_LEN: usize = 8;
/// The most results shown.
const MAX_RESULTS: usize = 60;

#[derive(Clone, Copy, PartialEq, Debug)]
pub(super) enum Mode {
    All,
    Users,
    Text,
    Voice,
    Servers,
}

#[derive(Clone, Copy, PartialEq)]
enum Target {
    Channel(Id),
    Voice(Id),
    User(Id),
    Guild(Id),
}

#[derive(Clone, Copy, PartialEq)]
enum Look {
    Avatar,
    Hash,
    Voice,
    Thread,
}

/// One row: a section header, or somewhere to go.
#[derive(Clone)]
enum Row {
    Header(String),
    Item { label: String, sub: String, avatar: Option<String>, look: Look, to: Target },
}

/// The open switcher: what's typed and its rows (worked out again only when
/// the text changes).
#[derive(Default)]
pub struct Switcher {
    pub query: String,
    rows: Option<(String, Vec<Row>)>,
    /// Everything there is to find, made ready at the first letter: each one
    /// after that only compares, however many servers you're in.
    index: Option<Index>,
}

/// One thing the switcher can find.
struct Entry {
    /// Its name and what is under it, as searched: lower case, no `#`.
    name: Box<str>,
    sub: std::rc::Rc<str>,
    /// The searches it is in besides [`Mode::All`].
    mode: Option<Mode>,
    to: Found,
}

#[derive(Clone, Copy, PartialEq, Debug)]
pub(super) enum Found {
    Channel(Id),
    Friend(Id),
    Guild(Id),
}

/// In Discord's order: DMs, friends, then each server and its channels.
#[derive(Default)]
pub(super) struct Index {
    entries: Vec<Entry>,
    /// The last search and all it found (places in `entries`): what's typed
    /// after it is only looked for among those.
    last: Option<(Mode, String, Vec<u32>)>,
}

impl Index {
    fn add(&mut self, name: &str, sub: std::rc::Rc<str>, mode: Option<Mode>, to: Found) {
        self.entries.push(Entry { name: name.trim_start_matches('#').to_lowercase().into(), sub, mode, to });
    }

    /// Only what `keep` says from now on.
    pub(super) fn keep(&mut self, keep: impl Fn(Found) -> bool) {
        self.entries.retain(|e| keep(e.to));
        self.last = None;
    }

    /// The best [`MAX_RESULTS`] for `q` (lower case), best first.
    pub(super) fn search(&mut self, mode: Mode, q: &str) -> Vec<Found> {
        let before = self.last.take().filter(|(m, asked, _)| *m == mode && q.contains(asked.as_str())).map(|(_, _, at)| at);
        let mut ranked: [Vec<Found>; 3] = Default::default();
        let mut all = Vec::new();
        let mut look = |at: u32| {
            let entry = &self.entries[at as usize];
            if mode != Mode::All && entry.mode != Some(mode) {
                return;
            }
            if let Some(rank) = score(&entry.name, &entry.sub, q) {
                all.push(at);
                let best = &mut ranked[rank as usize];
                if best.len() < MAX_RESULTS {
                    best.push(entry.to);
                }
            }
        };
        match before {
            Some(places) => places.into_iter().for_each(&mut look),
            None => (0..self.entries.len() as u32).for_each(&mut look),
        }
        self.last = Some((mode, q.to_string(), all));
        let mut found = ranked.concat();
        found.truncate(MAX_RESULTS);
        found
    }
}

fn mode_of(q: &str) -> (Mode, &str) {
    match q.chars().next() {
        Some('@') => (Mode::Users, &q[1..]),
        Some('#') => (Mode::Text, &q[1..]),
        Some('!') => (Mode::Voice, &q[1..]),
        Some('*') => (Mode::Servers, &q[1..]),
        _ => (Mode::All, q),
    }
}

/// Discord ranks names that start with what's typed above ones that only
/// contain it. (All in lower case.)
fn score(name: &str, sub: &str, q: &str) -> Option<u8> {
    if q.is_empty() {
        Some(2)
    } else if name.starts_with(q) {
        Some(0)
    } else if name.contains(q) {
        Some(1)
    } else if sub.contains(q) {
        Some(2)
    } else {
        None
    }
}

impl RustCord {
    /// Open the quick switcher, remembering the frame: the click or key that
    /// opened it is not a click outside it.
    pub fn open_switcher(&mut self, ctx: &egui::Context) {
        // (Read before `data_mut`: asking the context for anything inside its
        // closure waits on the lock that closure holds, and froze RustCord.)
        let pass = ctx.cumulative_pass_nr();
        ctx.data_mut(|d| {
            d.insert_temp(egui::Id::new("switcher_opened"), pass);
            // Each opening starts on the top result.
            d.remove::<usize>(egui::Id::new(SWITCHER_SEL));
        });
        self.switcher = Some(Switcher::default());
    }

    /// Closes the quick switcher, forgetting its highlighted result.
    pub fn close_switcher(&mut self, ctx: &egui::Context) {
        self.switcher = None;
        ctx.data_mut(|d| d.remove::<usize>(egui::Id::new(SWITCHER_SEL)));
    }

    /// Remembers `channel` for "Previous Channels" (newest first).
    pub fn remember_visit(&mut self, channel: Id) {
        self.channel_history.retain(|c| *c != channel);
        self.channel_history.insert(0, channel);
        self.channel_history.truncate(HISTORY_LEN);
    }

    fn channel_row(&self, ctx: &egui::Context, id: Id) -> Option<Row> {
        let c = self.store.channels.get(&id)?;
        if self.store.is_hidden(c) {
            return None;
        }
        let (label, sub, avatar, look) = match c.guild_id {
            None => {
                let avatar = match c.kind {
                    channel_kind::GROUP_DM => Some(super::group_dm_icon(ctx, c, 64)),
                    _ => c.recipients.first().map(|u| u.avatar_or_default(64)),
                };
                (self.store.label(c), crate::i18n::tr("Direct Message").to_string(), avatar, Look::Avatar)
            }
            Some(g) => {
                let server = self.store.guilds.get(&g).map(|gs| gs.guild.name.clone()).unwrap_or_default();
                let look = if channel_kind::is_voice(c.kind) {
                    Look::Voice
                } else if channel_kind::is_thread(c.kind) {
                    Look::Thread
                } else {
                    Look::Hash
                };
                let name = c.name.clone().unwrap_or_default();
                (if look == Look::Hash { format!("#{name}") } else { name }, server, None, look)
            }
        };
        let to = if look == Look::Voice { Target::Voice(id) } else { Target::Channel(id) };
        Some(Row::Item { label, sub, avatar, look, to })
    }

    /// Nothing typed: Discord's sections.
    fn switcher_suggestions(&self, ctx: &egui::Context) -> Vec<Row> {
        let current = self.current_channel;
        let mut taken: Vec<Id> = current.into_iter().collect();
        let previous: Vec<(Id, Row)> = self.channel_history.iter().filter(|c| Some(**c) != current).filter_map(|c| Some((*c, self.channel_row(ctx, *c)?))).collect();
        taken.extend(previous.iter().take(3).map(|(c, _)| *c));
        let mut rest = Vec::new();
        // Drafts: channels with something typed and not sent.
        let mut drafts: Vec<Id> = self.drafts.iter().filter(|(c, text)| !text.trim().is_empty() && !taken.contains(c)).map(|(c, _)| *c).collect();
        drafts.sort_by(|a, b| b.cmp(a));
        let drafts: Vec<Row> = drafts
            .into_iter()
            .filter(|c| self.store.channels.get(c).is_some_and(|ch| ch.guild_id.is_none() || self.store.can_send(ch)))
            .filter_map(|c| {
                taken.push(c);
                self.channel_row(ctx, c)
            })
            .collect();
        if !drafts.is_empty() {
            rest.push(Row::Header(crate::i18n::tr("Drafts").to_string()));
            rest.extend(drafts);
        }
        // Mentions: where someone pinged you.
        let mut mentioned: Vec<Id> = self.store.read_states.iter().filter(|(c, rs)| rs.mentions > 0 && !taken.contains(c)).map(|(c, _)| *c).collect();
        mentioned.sort_by_key(|c| std::cmp::Reverse(self.store.channels.get(c).and_then(|ch| ch.last_message_id)));
        let mentions: Vec<Row> = mentioned
            .into_iter()
            .filter_map(|c| {
                taken.push(c);
                self.channel_row(ctx, c)
            })
            .collect();
        if !mentions.is_empty() {
            rest.push(Row::Header(crate::i18n::tr("Mentions").to_string()));
            rest.extend(mentions);
        }
        // The open server's unread channels and joined threads.
        if let Some(g) = self.current_guild.filter(|g| self.store.guilds.contains_key(g)) {
            let mut unread = Vec::new();
            for row in self.store.channel_rows(g) {
                if let ChannelRow::Channel { id, kind, .. } = row {
                    if channel_kind::is_text(kind) && !taken.contains(&id) && self.store.is_unread(id) {
                        unread.extend(self.channel_row(ctx, id));
                        taken.push(id);
                    }
                }
            }
            for t in self.store.joined_threads.iter().filter(|t| !taken.contains(t)) {
                if self.store.channels.get(t).is_some_and(|c| c.guild_id == Some(g)) && self.store.is_unread(*t) {
                    unread.extend(self.channel_row(ctx, *t));
                }
            }
            if !unread.is_empty() {
                rest.push(Row::Header(crate::i18n::tr("Unread Channels").to_string()));
                rest.extend(unread);
            }
        }
        // Three previous channels with other sections, seven without.
        let keep = if rest.is_empty() { 7 } else { 3 };
        let mut rows = Vec::new();
        if !previous.is_empty() {
            rows.push(Row::Header(crate::i18n::tr("Previous Channels").to_string()));
            rows.extend(previous.into_iter().take(keep).map(|(_, r)| r));
        }
        rows.extend(rest);
        rows
    }

    /// Everything the switcher finds, by name.
    pub(super) fn switcher_index(&self) -> Index {
        let mut index = Index::default();
        let direct: std::rc::Rc<str> = crate::i18n::tr("Direct Message").to_lowercase().into();
        let mut dm_with = std::collections::HashSet::new();
        for id in self.store.dm_list().iter().copied() {
            let Some(c) = self.store.channels.get(&id).filter(|c| !self.store.is_hidden(c)) else { continue };
            let one = c.kind == channel_kind::DM;
            if one {
                dm_with.extend(c.recipients.first().map(|u| u.id));
            }
            index.add(&self.store.label(c), direct.clone(), one.then_some(Mode::Users), Found::Channel(id));
        }
        for r in self.store.relationships.values().filter(|r| r.kind == 1 && !dm_with.contains(&r.id)) {
            if let Some(u) = self.store.users.get(&r.id) {
                index.add(u.display_name(), u.username.to_lowercase().into(), Some(Mode::Users), Found::Friend(u.id));
            }
        }
        for gid in &self.store.guild_order {
            let Some(g) = self.store.guilds.get(gid) else { continue };
            index.add(&g.guild.name, "".into(), Some(Mode::Servers), Found::Guild(*gid));
            let server: std::rc::Rc<str> = g.guild.name.to_lowercase().into();
            for row in self.store.channel_rows(*gid) {
                let ChannelRow::Channel { id, name, kind, .. } = row else { continue };
                let (text, voice) = (channel_kind::is_text(kind), channel_kind::is_voice(kind));
                // (Not a channel ShowHiddenChannels lists locked.)
                if (text || voice) && self.store.channels.get(&id).is_some_and(|c| !self.store.is_hidden(c)) {
                    index.add(&name, server.clone(), Some(if voice { Mode::Voice } else { Mode::Text }), Found::Channel(id));
                }
            }
        }
        index
    }

    fn found_row(&self, ctx: &egui::Context, found: Found) -> Option<Row> {
        match found {
            Found::Channel(id) => self.channel_row(ctx, id),
            Found::Friend(id) => {
                let u = self.store.users.get(&id)?;
                Some(Row::Item { label: crate::streamer::name(u).into_owned(), sub: crate::streamer::username(u).into_owned(), avatar: Some(u.avatar_or_default(64)), look: Look::Avatar, to: Target::User(id) })
            }
            Found::Guild(id) => {
                let g = &self.store.guilds.get(&id)?.guild;
                Some(Row::Item { label: g.name.clone(), sub: crate::i18n::tr("Server").to_string(), avatar: g.icon_url(64), look: Look::Avatar, to: Target::Guild(id) })
            }
        }
    }

    /// What's typed, searched in `mode`.
    fn switcher_search(&self, ctx: &egui::Context, index: &mut Index, mode: Mode, q: &str) -> Vec<Row> {
        let found = index.search(mode, q);
        let mut rows: Vec<Row> = Vec::with_capacity(found.len() + 1);
        let header = match mode {
            Mode::All => None,
            Mode::Users => Some(match self.current_guild.and_then(|g| self.store.guilds.get(&g)) {
                Some(gs) => crate::i18n::trf("Search friends and users in: {name}", &[("name", &gs.guild.name)]),
                None => crate::i18n::tr("Searching All Users").to_string(),
            }),
            Mode::Text => Some(crate::i18n::tr("Searching Text Channels").to_string()),
            Mode::Voice => Some(crate::i18n::tr("Searching Voice Channels").to_string()),
            Mode::Servers => Some(crate::i18n::tr("Searching Servers").to_string()),
        };
        rows.extend(header.map(Row::Header));
        rows.extend(found.into_iter().filter_map(|f| self.found_row(ctx, f)));
        rows
    }

    pub fn switcher_ui(&mut self, ctx: &egui::Context) {
        let Some(mut sw) = self.switcher.take() else { return };
        let t = self.theme.clone();
        let q = sw.query.trim().to_lowercase();
        let rows = match sw.rows.take() {
            Some((asked, rows)) if asked == q => rows,
            _ => {
                let (mode, rest) = mode_of(&q);
                if mode == Mode::All && rest.is_empty() {
                    self.switcher_suggestions(ctx)
                } else {
                    let index = sw.index.get_or_insert_with(|| self.switcher_index());
                    self.switcher_search(ctx, index, mode, rest.trim())
                }
            }
        };
        let picks: Vec<usize> = rows.iter().enumerate().filter(|(_, r)| matches!(r, Row::Item { .. })).map(|(i, _)| i).collect();

        let mut chosen: Option<Target> = None;
        let mut close = ctx.input(|i| i.key_pressed(Key::Escape));
        egui::Window::new("switcher")
            .title_bar(false)
            .collapsible(false)
            // As tall as its results (a fixed height of 0 squeezed the list
            // to two rows).
            .auto_sized()
            .min_width(560.0)
            .max_width(560.0)
            .anchor(Align2::CENTER_TOP, vec2(0.0, 90.0))
            .frame(Frame::window(&ctx.style()).fill(t.bg_secondary).inner_margin(16.0).rounding(8.0))
            .show(ctx, |ui| {
                ui.label(RichText::new(crate::i18n::tr("Search for servers, channels or DMs")).font(bold_font(13.0)).color(t.header_secondary));
                ui.add_space(6.0);
                let r = ui.add(TextEdit::singleline(&mut sw.query).hint_text(crate::i18n::tr("Where would you like to go?")).desired_width(f32::INFINITY).font(FontId::proportional(18.0)).margin(vec2(10.0, 10.0)));
                r.request_focus();
                // The highlighted result: ↑ / ↓ move it, as in Discord, and it
                // goes back to the top when what you typed changes.
                let sel_id = egui::Id::new(SWITCHER_SEL);
                let mut sel = if r.changed() { 0 } else { ui.data(|d| d.get_temp::<usize>(sel_id)).unwrap_or(0) };
                let (up, down) = ui.input(|i| (i.key_pressed(Key::ArrowUp), i.key_pressed(Key::ArrowDown)));
                if down {
                    sel += 1;
                }
                if up {
                    sel = sel.saturating_sub(1);
                }
                sel = sel.min(picks.len().saturating_sub(1));
                ui.data_mut(|d| d.insert_temp(sel_id, sel));
                let sel_row = picks.get(sel).copied();
                if ui.input(|i| i.key_pressed(Key::Enter)) {
                    if let Some(Row::Item { to, .. }) = sel_row.and_then(|i| rows.get(i)) {
                        chosen = Some(*to);
                    }
                }
                ui.add_space(8.0);
                crate::ui::scroll::vertical().max_height(360.0).show(ui, |ui| {
                    for (i, row) in rows.iter().enumerate() {
                        match row {
                            Row::Header(text) => {
                                ui.add_space(6.0);
                                ui.label(RichText::new(text.to_uppercase()).font(bold_font(12.0)).color(t.header_secondary));
                                ui.add_space(2.0);
                            }
                            Row::Item { label, sub, avatar, look, to } => {
                                let (rect, resp) = ui.allocate_exact_size(vec2(ui.available_width(), 36.0), Sense::click());
                                let resp = resp.on_hover_cursor(egui::CursorIcon::PointingHand);
                                let is_sel = sel_row == Some(i);
                                if resp.hovered() || (is_sel && (!q.is_empty() || sel > 0)) {
                                    ui.painter().rect_filled(rect, 4.0, t.bg_hover);
                                }
                                if is_sel && (up || down) {
                                    resp.scroll_to_me(None);
                                }
                                let av = Rect::from_center_size(pos2(rect.left() + 18.0, rect.center().y), vec2(22.0, 22.0));
                                match look {
                                    Look::Avatar => paint_avatar(ui, av, avatar.clone(), label),
                                    Look::Hash => super::paint_hashtag(ui.painter(), Rect::from_center_size(av.center(), vec2(18.0, 18.0)), t.text_muted),
                                    Look::Voice | Look::Thread => {
                                        let glyph = if *look == Look::Voice { icon::VOICE } else { icon::THREAD };
                                        ui.painter().text(av.center(), Align2::CENTER_CENTER, glyph, icon_font(18.0), t.text_muted);
                                    }
                                }
                                let label_w = (rect.width() - 38.0 - 160.0).max(80.0);
                                let galley = ui.painter().layout(label.clone(), FontId::proportional(15.0), t.header_primary, label_w);
                                ui.painter().with_clip_rect(Rect::from_min_size(pos2(rect.left() + 38.0, rect.top()), vec2(label_w, rect.height()))).galley(pos2(rect.left() + 38.0, rect.center().y - galley.size().y / 2.0), galley, t.header_primary);
                                ui.painter().text(rect.right_center() - vec2(10.0, 0.0), Align2::RIGHT_CENTER, sub, FontId::proportional(12.0), t.text_muted);
                                if resp.clicked() {
                                    chosen = Some(*to);
                                }
                            }
                        }
                    }
                });
                // Discord's tip under the results.
                ui.add_space(10.0);
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 4.0;
                    ui.label(RichText::new(crate::i18n::tr("PROTIP:")).font(bold_font(12.0)).color(Color32::from_rgb(35, 165, 90)));
                    ui.label(RichText::new(crate::i18n::tr("Start searches with @ # ! * to narrow results.")).size(12.0).color(t.text_muted));
                });
                // The click on "Find or start a conversation" that opened this is still
                // this frame's click: it used to close the switcher at once.
                let opened = ui.data(|d| d.get_temp::<u64>(egui::Id::new("switcher_opened"))).unwrap_or(0);
                let fresh = ui.ctx().cumulative_pass_nr() <= opened + 1;
                if !fresh && ui.input(|i| i.pointer.any_click()) && !ui.rect_contains_pointer(ui.max_rect()) {
                    close = true;
                }
            });

        if let Some(to) = chosen {
            self.close_switcher(ctx);
            match to {
                Target::Channel(id) => {
                    let guild = self.store.channels.get(&id).and_then(|c| c.guild_id);
                    self.current_guild = guild;
                    self.select_channel(Some(id));
                }
                // (Discord joins a voice channel picked here.)
                Target::Voice(id) => {
                    self.current_guild = self.store.channels.get(&id).and_then(|c| c.guild_id);
                    self.join_voice(id);
                }
                Target::User(id) => self.open_dm_with(id, String::new()),
                Target::Guild(id) => self.select_guild(Some(id)),
            }
            return;
        }
        if close {
            self.close_switcher(ctx);
        } else {
            sw.rows = Some((q, rows));
            self.switcher = Some(sw);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prefixes_pick_what_is_searched() {
        assert!(mode_of("@vic") == (Mode::Users, "vic"));
        assert!(mode_of("#gen") == (Mode::Text, "gen"));
        assert!(mode_of("!lounge") == (Mode::Voice, "lounge"));
        assert!(mode_of("*rust") == (Mode::Servers, "rust"));
        assert!(mode_of("general") == (Mode::All, "general"));
        assert_eq!(score("general", "s", "gen"), Some(0));
        assert_eq!(score("off-general", "s", "gen"), Some(1));
        assert_eq!(score("lobby", "general server", "gen"), Some(2));
        assert_eq!(score("lobby", "s", "gen"), None);
    }

    #[test]
    fn typing_on_finds_what_a_new_search_does_and_at_once() {
        // (200 servers of 100 channels.)
        let mut index = Index::default();
        for g in 0..200u64 {
            index.add(&format!("Server {g}"), "".into(), Some(Mode::Servers), Found::Guild(Id(g)));
            let server: std::rc::Rc<str> = format!("server {g}").into();
            for c in 0..100 {
                let id = 1000 + g * 100 + c;
                index.add(&format!("#Room-{}", id * 7919 % 100_003), server.clone(), Some(Mode::Text), Found::Channel(Id(id)));
            }
        }
        let fresh = |index: &mut Index, mode, q: &str| {
            index.last = None;
            index.search(mode, q)
        };
        let started = std::time::Instant::now();
        let typed: Vec<_> = ["r", "ro", "room", "room-4", "room-42"].iter().map(|q| index.search(Mode::All, q)).collect();
        let took = started.elapsed();
        assert_eq!(typed[4], fresh(&mut index, Mode::All, "room-42"));
        assert!(!typed[4].is_empty() && typed[4].len() <= MAX_RESULTS);
        // Deleting a letter, or another mode, looks through everything again.
        assert_eq!(index.search(Mode::All, "room-4"), typed[3]);
        assert_eq!(index.search(Mode::Servers, "server 19").len(), 11);
        assert_eq!(index.search(Mode::Text, "server 19").len(), MAX_RESULTS);
        assert_eq!(index.search(Mode::Users, "room"), []);
        assert!(took.as_millis() < 500, "{took:?} for five letters");
    }
}
