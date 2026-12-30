//! Search Everywhere (Ctrl/Cmd + Shift + F): one search over your servers and
//! DMs. The left side picks where (a right-click on a server, or on Direct
//! Messages, picks channels or DMs there) and whose messages.
//!
//! Names and the messages already in memory are found as you type, without
//! asking Discord anything. Enter asks Discord's own message search: once
//! for each place, two at a time and never more than [`MOST_PLACES`], each
//! place's results showing as they come.

use super::paint_avatar;
use super::switcher::{Found, Index, Mode};
use crate::app::RustCord;
use crate::backend::Command;
use crate::i18n::{tr, trf};
use crate::style::{bold_font, icon, icon_font, medium, Theme, POPOUT_SHADOW};
use discord::http::{SearchQuery, SEARCH_PAGE};
use discord::model::{channel_kind, Id, Message};
use eframe::egui::{self, pos2, vec2, Align2, Color32, FontId, Frame, Key, Margin, Order, Pos2, Rect, Rounding, Sense, Stroke, TextEdit, Ui};
use std::collections::{HashMap, VecDeque};
use std::ops::Range;

/// The places one search asks at most: with more servers than this, those
/// something happened in last (your DMs always count).
const MOST_PLACES: usize = 10;
/// Discord is asked about this many places at once.
const AT_ONCE: usize = 2;
/// Names shown above the messages.
const MOST_NAMES: usize = 6;
/// Messages in memory shown before Discord is asked.
const MOST_LOCAL: usize = 100;
const LEFT: f32 = 236.0;

/// Your DMs (`None`) or a server.
type Place = Option<Id>;

/// What the right-click list picks.
#[derive(Clone, Copy, PartialEq)]
enum Pick {
    /// The channels of a server, or the DMs, to look in.
    Within(Place),
    People,
}

/// Where to look, and whose messages. Nothing picked: everywhere, everyone's.
#[derive(Clone, Default, PartialEq)]
struct Scope {
    places: Vec<Place>,
    /// Only these channels (or DMs) of a place.
    within: HashMap<Place, Vec<Id>>,
    people: Vec<Id>,
}

impl Scope {
    fn covers(&self, place: Place, channel: Id) -> bool {
        (self.places.is_empty() || self.places.contains(&place)) && self.within.get(&place).is_none_or(|only| only.contains(&channel))
    }

    fn toggle(&mut self, place: Place) {
        if self.places.contains(&place) {
            self.places.retain(|p| *p != place);
            self.within.remove(&place);
        } else {
            self.places.push(place);
        }
    }

    /// Picking a channel picks its place; with none left, all of it counts again.
    fn toggle_within(&mut self, place: Place, channel: Id) {
        let only = self.within.entry(place).or_default();
        toggle(only, channel);
        if only.is_empty() {
            self.within.remove(&place);
        } else if !self.places.contains(&place) {
            self.places.push(place);
        }
    }
}

fn toggle(list: &mut Vec<Id>, id: Id) {
    match list.iter().position(|x| *x == id) {
        Some(i) => drop(list.remove(i)),
        None => list.push(id),
    }
}

/// A message found.
struct Hit {
    channel: Id,
    msg: Id,
    who: String,
    avatar: String,
    place: String,
    time: std::rc::Rc<str>,
    text: String,
    /// What was typed, in `text`.
    marked: Option<Range<usize>>,
}

struct Name {
    label: String,
    sub: String,
    avatar: Option<String>,
    glyph: &'static str,
    to: Found,
}

/// A search sent to Discord.
struct Run {
    query: String,
    scope: Scope,
    /// Its number: answers to an earlier one are dropped.
    number: u64,
    /// Places not asked yet, and how many results come before the page wanted.
    waiting: VecDeque<(Place, u32)>,
    asked: usize,
    /// Places with more results than shown: where their next page starts.
    more: Vec<(Place, u32)>,
    total: u64,
    failed: Vec<String>,
    /// Servers left out (see [`MOST_PLACES`]).
    left_out: usize,
}

impl Run {
    fn busy(&self) -> bool {
        self.asked > 0 || !self.waiting.is_empty()
    }
}

/// The open window.
#[derive(Default)]
pub struct Universal {
    query: String,
    scope: Scope,
    opened: u64,
    /// The right-click list: what for, where, and what's typed in it.
    pick: Option<(Pick, Pos2, String)>,
    /// The pass it opened in: that click isn't one outside it.
    picked_at: u64,
    index: Option<Index>,
    /// What `names` and `hits` were made for.
    asked: Option<(String, Scope)>,
    names: Vec<Name>,
    hits: Vec<Hit>,
    run: Option<Run>,
    sel: usize,
    runs: u64,
}

impl Universal {
    /// Open the list beside the row clicked.
    fn open_pick(&mut self, ui: &Ui, pick: Pick, row: &egui::Response) {
        self.pick = Some((pick, row.rect.right_top() + vec2(6.0, 0.0), String::new()));
        self.picked_at = ui.ctx().cumulative_pass_nr();
    }
}

/// `text` without Markdown's signs, what's behind spoilers covered.
fn unmarked(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    // (Every other part is between two `||`; a last one without its end isn't.)
    let parts: Vec<&str> = text.split("||").collect();
    for (i, part) in parts.iter().enumerate() {
        if i % 2 == 1 && i + 1 < parts.len() {
            out.extend(std::iter::repeat_n('█', part.chars().count().min(12)));
        } else {
            out += part;
        }
    }
    for sign in ["```", "**", "__", "~~"] {
        out = out.replace(sign, "");
    }
    out
}

/// One line of `text`, starting shortly before `q` (in lower case), and where
/// `q` is in it.
fn snippet(text: &str, q: &str) -> (String, Option<Range<usize>>) {
    const BEFORE: usize = 28;
    const MOST: usize = 220;
    let line: String = text.split_whitespace().collect::<Vec<_>>().join(" ");
    let Some(at) = find(&line, q) else { return (line.chars().take(MOST).collect(), None) };
    // (Whole words, where there's one to start at.)
    let start = match line[..at.start].char_indices().rev().nth(BEFORE) {
        Some((i, _)) => line[i..at.start].find(' ').map_or(i, |space| i + space + 1),
        None => 0,
    };
    let lead = if start > 0 { "…" } else { "" };
    let shown: String = line[start..].chars().take(MOST).collect();
    let shift = |i: usize| i - start + lead.len();
    let marked = shift(at.start)..shift(at.end);
    let out = format!("{lead}{shown}");
    (out.clone(), (marked.end <= out.len()).then_some(marked))
}

/// Where `q` (lower case) is in `text`, whatever its case, in bytes of `text`.
fn find(text: &str, q: &str) -> Option<Range<usize>> {
    let first = q.chars().next()?;
    text.char_indices().filter(|(_, c)| c.to_lowercase().next() == Some(first)).find_map(|(at, _)| {
        let mut want = q.chars();
        let mut next = want.next();
        for (i, c) in text[at..].char_indices() {
            for low in c.to_lowercase() {
                match next {
                    None => break,
                    Some(w) if w == low => next = want.next(),
                    Some(_) => return None,
                }
            }
            if next.is_none() {
                return Some(at..at + i + c.len_utf8());
            }
        }
        None
    })
}

impl RustCord {
    pub fn toggle_universal(&mut self, ctx: &egui::Context) {
        self.universal = match self.universal {
            Some(_) => None,
            None => Some(Universal { opened: ctx.cumulative_pass_nr(), ..Default::default() }),
        };
    }

    fn place_of(&self, channel: Id) -> Place {
        self.store.channels.get(&channel).and_then(|c| c.guild_id)
    }

    fn hit(&self, m: &Message, q: &str) -> Hit {
        let guild = self.place_of(m.channel_id);
        let (text, marked) = snippet(&unmarked(&self.named_mentions(m, &m.content)), q);
        let channel = self.store.channels.get(&m.channel_id);
        let place = match guild.and_then(|g| self.store.guilds.get(&g)) {
            Some(g) => format!("#{} · {}", self.store.channel_name(m.channel_id), g.guild.name),
            None => channel.map(|c| self.store.label(c)).unwrap_or_default(),
        };
        Hit {
            channel: m.channel_id,
            msg: m.id,
            who: self.author_name(m),
            avatar: m.author.avatar_or_default(64),
            place,
            time: super::format_timestamp(&m.timestamp),
            text: if text.is_empty() { tr("Attachment").to_string() } else { text },
            marked,
        }
    }

    /// The names and the messages in memory that match, newest first.
    fn universal_local(&self, u: &mut Universal, q: &str) {
        u.names.clear();
        u.hits.clear();
        if q.is_empty() && u.scope.people.is_empty() {
            return;
        }
        if !q.is_empty() && u.scope.people.is_empty() {
            let scope = &u.scope;
            let index = u.index.get_or_insert_with(|| {
                let mut index = self.switcher_index();
                index.keep(|found| match found {
                    Found::Channel(c) => scope.covers(self.place_of(c), c),
                    Found::Friend(_) => scope.places.is_empty(),
                    Found::Guild(g) => scope.places.is_empty() || scope.places.contains(&Some(g)),
                });
                index
            });
            // (Not each channel of a server for the server's name.)
            let named = |n: &Name| find(&n.label, q).is_some() || (matches!(n.to, Found::Friend(_)) && find(&n.sub, q).is_some());
            u.names = index.search(Mode::All, q).into_iter().filter_map(|found| self.universal_name(found)).filter(named).take(MOST_NAMES).collect();
        }
        let mut found: Vec<&Message> = Vec::new();
        for (channel, cm) in self.store.messages.iter() {
            if !u.scope.covers(self.place_of(*channel), *channel) {
                continue;
            }
            let fits = |m: &&Message| (u.scope.people.is_empty() || u.scope.people.contains(&m.author.id)) && (q.is_empty() || find(&m.content, q).is_some());
            found.extend(cm.list.iter().rev().filter(fits).take(MOST_LOCAL));
        }
        found.sort_unstable_by_key(|m| std::cmp::Reverse(m.id));
        u.hits = found.into_iter().take(MOST_LOCAL).map(|m| self.hit(m, q)).collect();
    }

    fn universal_name(&self, found: Found) -> Option<Name> {
        let name = |label: String, sub: String, avatar, glyph| Some(Name { label, sub, avatar, glyph, to: found });
        match found {
            Found::Channel(id) => {
                let c = self.store.channels.get(&id)?;
                match c.guild_id.and_then(|g| self.store.guilds.get(&g)) {
                    Some(g) => name(self.store.channel_name(id), g.guild.name.clone(), None, if channel_kind::is_voice(c.kind) { icon::VOICE } else { "" }),
                    None => name(self.store.label(c), tr("Direct Message").into(), c.recipients.first().map(|u| u.avatar_or_default(64)), ""),
                }
            }
            Found::Friend(id) => {
                let u = self.store.users.get(&id)?;
                name(crate::streamer::name(u).into_owned(), crate::streamer::username(u).into_owned(), Some(u.avatar_or_default(64)), "")
            }
            Found::Guild(id) => {
                let g = &self.store.guilds.get(&id)?.guild;
                name(g.name.clone(), tr("Server").into(), g.icon_url(64), icon::PEOPLE)
            }
        }
    }

    /// Ask Discord: each place picked, else your DMs and the servers something
    /// happened in last.
    fn universal_run(&self, u: &mut Universal, q: &str) {
        let mut places = u.scope.places.clone();
        if places.is_empty() {
            let mut servers: Vec<(Option<Id>, Id)> = self.store.guild_order.iter().map(|g| (None, *g)).collect();
            for c in self.store.channels.values() {
                if let Some(at) = c.guild_id.and_then(|g| servers.iter_mut().find(|(_, s)| *s == g)) {
                    at.0 = at.0.max(c.last_message_id);
                }
            }
            servers.sort_by_key(|(last, _)| std::cmp::Reverse(*last));
            places.push(None);
            places.extend(servers.into_iter().map(|(_, g)| Some(g)));
        }
        let left_out = places.len().saturating_sub(MOST_PLACES);
        places.truncate(MOST_PLACES);
        u.runs += 1;
        u.run = Some(Run {
            query: q.to_string(),
            scope: u.scope.clone(),
            number: u.runs,
            waiting: places.into_iter().map(|p| (p, 0)).collect(),
            asked: 0,
            more: Vec::new(),
            total: 0,
            failed: Vec::new(),
            left_out,
        });
        self.universal_ask(u);
    }

    fn universal_ask(&self, u: &mut Universal) {
        let Some(run) = &mut u.run else { return };
        while run.asked < AT_ONCE {
            let Some((place, offset)) = run.waiting.pop_front() else { return };
            run.asked += 1;
            let filters = SearchQuery {
                content: run.query.clone(),
                author_id: run.scope.people.clone(),
                channel_id: run.scope.within.get(&place).cloned().unwrap_or_default(),
                offset,
                ..Default::default()
            };
            self.backend.send(Command::SearchPlace { run: run.number, place, filters });
        }
    }

    pub fn universal_found(&mut self, number: u64, place: Place, offset: u32, result: Result<(u64, Vec<Message>), String>) {
        let Some(mut u) = self.universal.take() else { return };
        if let Some(run) = u.run.as_mut().filter(|r| r.number == number) {
            run.asked -= 1;
            match result {
                Ok((total, found)) => {
                    if offset == 0 {
                        run.total += total;
                    }
                    let next = offset + SEARCH_PAGE;
                    if u64::from(next) < total && !found.is_empty() {
                        run.more.push((place, next));
                    }
                    let q = run.query.to_lowercase();
                    // (The demo answers every place with all it has.)
                    let fresh: Vec<Hit> = found
                        .iter()
                        .filter(|m| !self.demo || run.scope.covers(self.place_of(m.channel_id), m.channel_id))
                        .filter(|m| !u.hits.iter().any(|h| h.msg == m.id))
                        .map(|m| self.hit(m, &q))
                        .collect();
                    u.hits.extend(fresh);
                    u.hits.sort_by_key(|h| std::cmp::Reverse(h.msg));
                }
                Err(e) => run.failed.push(e),
            }
            self.universal_ask(&mut u);
        }
        self.universal = Some(u);
        self.ctx.request_repaint();
    }

    pub fn universal_ui(&mut self, ctx: &egui::Context) {
        let Some(mut u) = self.universal.take() else { return };
        let t = self.theme.clone();
        let screen = ctx.screen_rect();
        let mut close = false;
        let fresh = ctx.cumulative_pass_nr() <= u.opened + 1;
        egui::Area::new(egui::Id::new("universal_dim")).order(Order::Foreground).fixed_pos(screen.min).show(ctx, |ui| {
            let r = ui.allocate_exact_size(screen.size(), Sense::click()).1;
            ui.painter().rect_filled(screen, 0.0, Color32::from_black_alpha(150));
            close |= super::pressed_with_mouse(&r) && u.pick.is_none() && !fresh;
        });
        if ctx.input_mut(|i| i.consume_key(egui::Modifiers::NONE, Key::Escape)) {
            // (The list on top goes first.)
            close |= u.pick.take().is_none();
        }

        // Found again when the text or the places change, not each frame.
        let q = u.query.trim().to_lowercase();
        if !u.asked.as_ref().is_some_and(|(asked, scope)| *asked == q && *scope == u.scope) {
            if u.asked.as_ref().is_none_or(|(_, scope)| *scope != u.scope) {
                u.index = None;
            }
            (u.sel, u.run) = (0, None);
            self.universal_local(&mut u, &q);
            u.asked = Some((q.clone(), u.scope.clone()));
        }

        let size = vec2((screen.width() - 48.0).clamp(420.0, 900.0), (screen.height() - 96.0).clamp(260.0, 620.0));
        let mut go: Option<Found> = None;
        let mut jump: Option<(Id, Id)> = None;
        egui::Area::new(egui::Id::new("universal")).order(Order::Foreground).fixed_pos(screen.center() - size / 2.0).show(ctx, |ui| {
            Frame::none().fill(t.surface_high).rounding(12.0).stroke(Stroke::new(1.0_f32, super::modal_border(&t))).shadow(POPOUT_SHADOW).show(ui, |ui| {
                let (rect, _) = ui.allocate_exact_size(size, Sense::click());
                let left = Rect::from_min_size(rect.min, vec2(LEFT, rect.height()));
                let right = Rect::from_min_max(left.right_top(), rect.max);
                ui.painter().rect_filled(left, Rounding { nw: 12.0, sw: 12.0, ..Default::default() }, crate::style::overlay(0.04));
                ui.painter().vline(left.right(), rect.y_range(), Stroke::new(1.0_f32, t.border_subtle));
                let mut side = ui.new_child(egui::UiBuilder::new().max_rect(left.shrink2(vec2(8.0, 12.0))).id_salt("universal_where"));
                self.universal_where(&mut side, &t, &mut u);
                let mut main = ui.new_child(egui::UiBuilder::new().max_rect(right.shrink(12.0)).id_salt("universal_found"));
                self.universal_results(&mut main, &t, &mut u, &q, fresh, &mut go, &mut jump);
            });
        });
        self.universal_pick(ctx, &t, &mut u);

        if let Some((channel, msg)) = jump {
            self.jump_to(channel, msg);
            return;
        }
        if let Some(found) = go {
            match found {
                Found::Channel(id) => {
                    self.current_guild = self.place_of(id);
                    self.select_channel(Some(id));
                }
                Found::Friend(id) => self.open_dm_with(id, String::new()),
                Found::Guild(id) => self.select_guild(Some(id)),
            }
            return;
        }
        if !close {
            self.universal = Some(u);
        }
    }

    /// The left side: Everywhere, Direct Messages, each server, and people.
    fn universal_where(&self, ui: &mut Ui, t: &Theme, u: &mut Universal) {
        ui.spacing_mut().item_spacing.y = 2.0;
        let people = if u.scope.people.is_empty() { tr("Anyone").to_string() } else { self.names_of(&u.scope.people) };
        heading(ui, t, tr("From"));
        let r = where_row(ui, t, None, icon::FRIENDS, &people, None, None);
        if r.clicked() || r.secondary_clicked() {
            u.open_pick(ui, Pick::People, &r);
        }
        ui.add_space(10.0);
        heading(ui, t, tr("Search in"));
        if where_row(ui, t, None, icon::SEARCH, tr("Everywhere"), None, Some(u.scope.places.is_empty())).clicked() {
            (u.scope.places, u.scope.within) = (Vec::new(), HashMap::new());
        }
        let hint = 34.0;
        let height = (ui.available_height() - hint).max(60.0);
        super::scroll::vertical().id_salt("universal_places").max_height(height).auto_shrink([false, false]).show_rows(ui, 34.0, self.store.guild_order.len() + 1, |ui, range| {
            for i in range {
                let place = i.checked_sub(1).map(|i| self.store.guild_order[i]);
                let picked = u.scope.within.get(&place).map(|only| only.len());
                let on = u.scope.places.contains(&place);
                let r = match place {
                    None => where_row(ui, t, None, icon::MESSAGE, tr("Direct Messages"), picked, Some(on)),
                    Some(g) => {
                        let Some(g) = self.store.guilds.get(&g) else { continue };
                        where_row(ui, t, Some(g.guild.icon_url(64)), "", &g.guild.name, picked, Some(on))
                    }
                };
                if r.clicked() {
                    u.scope.toggle(place);
                }
                if r.secondary_clicked() {
                    u.open_pick(ui, Pick::Within(place), &r);
                }
            }
        });
        let (r, _) = ui.allocate_exact_size(vec2(ui.available_width(), hint), Sense::hover());
        let text = ui.painter().layout(tr("Right-click a server or Direct Messages to pick channels.").into(), FontId::proportional(11.5), t.text_muted, r.width() - 12.0);
        ui.painter().galley(pos2(r.left() + 6.0, r.bottom() - text.size().y), text, t.text_muted);
    }

    fn names_of(&self, people: &[Id]) -> String {
        people.iter().filter_map(|id| self.store.users.get(id)).map(|u| crate::streamer::name(u)).collect::<Vec<_>>().join(", ")
    }

    #[allow(clippy::too_many_arguments)]
    fn universal_results(&self, ui: &mut Ui, t: &Theme, u: &mut Universal, q: &str, fresh: bool, go: &mut Option<Found>, jump: &mut Option<(Id, Id)>) {
        ui.spacing_mut().item_spacing.y = 0.0;
        // The search box.
        let (field, _) = ui.allocate_exact_size(vec2(ui.available_width(), 44.0), Sense::hover());
        ui.painter().rect(field, 8.0, t.input_bg, Stroke::new(1.0_f32, t.border_subtle));
        ui.painter().text(pos2(field.left() + 20.0, field.center().y), Align2::CENTER_CENTER, icon::SEARCH, icon_font(17.0), t.interactive_normal);
        let inside = Rect::from_min_max(pos2(field.left() + 38.0, field.top()), pos2(field.right() - 10.0, field.bottom()));
        let mut edit = ui.new_child(egui::UiBuilder::new().max_rect(inside).layout(egui::Layout::left_to_right(egui::Align::Center)));
        let typed = edit.add(
            TextEdit::singleline(&mut u.query)
                .id(egui::Id::new("universal_query"))
                .frame(false)
                .font(FontId::proportional(17.0))
                .text_color(t.text_normal)
                .hint_text(egui::RichText::new(tr("Search messages, channels, people and servers")).color(t.text_muted))
                .desired_width(f32::INFINITY),
        );
        if fresh || (u.pick.is_none() && !typed.has_focus()) {
            typed.request_focus();
        }
        ui.add_space(8.0);

        let can_ask = !q.is_empty() || !u.scope.people.is_empty();
        let more = u.run.as_ref().is_some_and(|r| !r.busy() && !r.more.is_empty());
        // The rows the arrow keys go through: ask Discord, names, messages, more.
        let (names, hits) = (u.names.len(), u.hits.len());
        let ask = usize::from(can_ask && u.run.is_none());
        let rows = ask + names + hits + usize::from(more);
        let (up, down, enter) = match u.pick {
            Some(_) => (false, false, false),
            None => ui.input(|i| (i.key_pressed(Key::ArrowUp), i.key_pressed(Key::ArrowDown), i.key_pressed(Key::Enter))),
        };
        if down {
            u.sel += 1;
        }
        if up {
            u.sel = u.sel.saturating_sub(1);
        }
        u.sel = u.sel.min(rows.saturating_sub(1));
        let (sel, moved) = (u.sel, up || down);
        let mut chosen = enter.then_some(sel).filter(|_| rows > 0);

        if !can_ask {
            let (r, _) = ui.allocate_exact_size(ui.available_size(), Sense::hover());
            ui.painter().text(r.center() - vec2(0.0, 34.0), Align2::CENTER_CENTER, icon::SEARCH, icon_font(40.0), t.interactive_muted);
            ui.painter().text(r.center() + vec2(0.0, 12.0), Align2::CENTER_CENTER, tr("Search everywhere at once"), bold_font(16.0), t.header_primary);
            ui.painter().text(r.center() + vec2(0.0, 36.0), Align2::CENTER_CENTER, tr("Pick servers, channels or people on the left to narrow it down."), FontId::proportional(13.0), t.text_muted);
            return;
        }
        if let Some(run) = &u.run {
            let (r, _) = ui.allocate_exact_size(vec2(ui.available_width(), 24.0), Sense::hover());
            let mut status = if run.busy() { tr("Searching…").to_string() } else { trf("{count} results", &[("count", &run.total)]) };
            if run.left_out > 0 {
                status += " · ";
                status += &trf("{count} quieter servers left out: pick them on the left", &[("count", &run.left_out)]);
            }
            if let Some(e) = run.failed.first() {
                status += " · ";
                status += e;
            }
            let color = if run.failed.is_empty() { t.text_muted } else { t.danger };
            line(ui, pos2(r.left() + 6.0, r.center().y), &status, FontId::proportional(12.5), color, r.width() - 12.0);
        }
        super::scroll::vertical().id_salt("universal_rows").auto_shrink([false, false]).show(ui, |ui| {
            let mut row = |ui: &mut Ui, at: usize, height: f32| {
                let (r, resp) = ui.allocate_exact_size(vec2(ui.available_width(), height), Sense::click());
                if at == sel && moved {
                    resp.scroll_to_me(None);
                }
                let shown = ui.is_rect_visible(r);
                if shown && (resp.hovered() || at == sel) {
                    ui.painter().rect_filled(r, 6.0, if at == sel { t.bg_selected } else { t.bg_hover });
                }
                if resp.on_hover_cursor(egui::CursorIcon::PointingHand).clicked() {
                    chosen = Some(at);
                }
                shown.then_some(r)
            };
            if ask == 1 {
                if let Some(r) = row(ui, 0, 40.0) {
                    let label = match u.query.trim() {
                        "" => trf("Search all messages from {name}", &[("name", &self.names_of(&u.scope.people))]),
                        q => trf("Search all messages for “{query}”", &[("query", &q)]),
                    };
                    ui.painter().text(pos2(r.left() + 20.0, r.center().y), Align2::CENTER_CENTER, icon::SEARCH, icon_font(16.0), t.accent);
                    line(ui, pos2(r.left() + 40.0, r.center().y), &label, medium(15.0), t.header_primary, r.width() - 110.0);
                    ui.painter().text(pos2(r.right() - 12.0, r.center().y), Align2::RIGHT_CENTER, tr("Enter"), FontId::proportional(12.0), t.text_muted);
                }
            }
            for (i, name) in u.names.iter().enumerate() {
                let Some(r) = row(ui, ask + i, 40.0) else { continue };
                let av = Rect::from_center_size(pos2(r.left() + 20.0, r.center().y), vec2(24.0, 24.0));
                match (&name.avatar, name.glyph, name.to) {
                    (None, "", Found::Channel(_)) => super::paint_hashtag(ui.painter(), av.shrink(3.0), t.text_muted),
                    (None, glyph, Found::Channel(_)) => drop(ui.painter().text(av.center(), Align2::CENTER_CENTER, glyph, icon_font(18.0), t.text_muted)),
                    (avatar, ..) => paint_avatar(ui, av, avatar.clone(), &name.label),
                }
                line(ui, pos2(r.left() + 40.0, r.center().y), &name.label, medium(15.0), t.header_primary, r.width() * 0.6);
                line_right(ui, pos2(r.right() - 12.0, r.center().y), &name.sub, FontId::proportional(12.0), t.text_muted, r.width() * 0.3);
            }
            for (i, hit) in u.hits.iter().enumerate() {
                let Some(r) = row(ui, ask + names + i, 58.0) else { continue };
                paint_avatar(ui, Rect::from_center_size(pos2(r.left() + 24.0, r.center().y), vec2(32.0, 32.0)), Some(hit.avatar.clone()), &hit.who);
                let x = r.left() + 50.0;
                let who = line(ui, pos2(x, r.top() + 19.0), &hit.who, medium(14.5), t.header_primary, r.width() * 0.3);
                let time = ui.painter().text(pos2(who.right() + 8.0, r.top() + 20.0), Align2::LEFT_CENTER, &hit.time, FontId::proportional(11.5), t.text_muted);
                line_right(ui, pos2(r.right() - 12.0, r.top() + 19.0), &hit.place, FontId::proportional(12.0), t.text_muted, (r.right() - 24.0 - time.right()).max(20.0));
                marked_line(ui, t, pos2(x, r.top() + 40.0), hit, FontId::proportional(14.5), r.right() - 12.0 - x);
            }
            if more {
                if let Some(r) = row(ui, ask + names + hits, 40.0) {
                    ui.painter().text(r.center(), Align2::CENTER_CENTER, tr("Load More"), medium(14.0), t.text_link);
                }
            }
            if names + hits == 0 && u.run.as_ref().is_some_and(|r| !r.busy()) {
                ui.add_space(60.0);
                let (r, _) = ui.allocate_exact_size(vec2(ui.available_width(), 30.0), Sense::hover());
                ui.painter().text(r.center(), Align2::CENTER_CENTER, tr("Nothing found."), FontId::proportional(15.0), t.text_muted);
            }
        });
        let Some(at) = chosen else { return };
        if at < ask {
            // (What it's sent as keeps the case typed.)
            let q = u.query.trim().to_string();
            self.universal_run(u, &q);
        } else if at < ask + names {
            *go = Some(u.names[at - ask].to);
        } else if let Some(hit) = u.hits.get(at - ask - names) {
            *jump = Some((hit.channel, hit.msg));
        } else if let Some(run) = &mut u.run {
            run.waiting.extend(run.more.drain(..));
            self.universal_ask(u);
        }
    }

    /// The list a right-click opens: channels, DMs or people, with a field to
    /// find one.
    fn universal_pick(&self, ctx: &egui::Context, t: &Theme, u: &mut Universal) {
        let Some((pick, at, mut typed)) = u.pick.take() else { return };
        let q = typed.trim().to_lowercase();
        let list = self.universal_choices(pick, &q, &u.scope);
        let picked = |scope: &Scope, id: Id| match pick {
            Pick::Within(place) => scope.within.get(&place).is_some_and(|only| only.contains(&id)),
            Pick::People => scope.people.contains(&id),
        };
        let height = 330.0_f32.min(ctx.screen_rect().height() - 40.0);
        let area = egui::Area::new(egui::Id::new("universal_pick")).order(Order::Tooltip).fixed_pos(at).constrain_to(ctx.screen_rect().shrink(8.0)).show(ctx, |ui| {
            Frame::none().fill(t.surface_high).rounding(8.0).stroke(Stroke::new(1.0_f32, super::modal_border(t))).shadow(POPOUT_SHADOW).inner_margin(Margin::same(8.0)).show(ui, |ui| {
                ui.set_width(250.0);
                ui.set_height(height);
                ui.spacing_mut().item_spacing.y = 2.0;
                let (field, _) = ui.allocate_exact_size(vec2(ui.available_width(), 32.0), Sense::hover());
                ui.painter().rect(field, 6.0, t.input_bg, Stroke::new(1.0_f32, t.border_subtle));
                let mut edit = ui.new_child(egui::UiBuilder::new().max_rect(field.shrink2(vec2(10.0, 0.0))).layout(egui::Layout::left_to_right(egui::Align::Center)));
                let hint = match pick {
                    Pick::People => tr("Find a person"),
                    Pick::Within(None) => tr("Find a DM"),
                    Pick::Within(_) => tr("Find a channel"),
                };
                edit.add(TextEdit::singleline(&mut typed).id(egui::Id::new("universal_pick_query")).frame(false).font(FontId::proportional(14.0)).text_color(t.text_normal).hint_text(egui::RichText::new(hint).color(t.text_muted)).desired_width(f32::INFINITY)).request_focus();
                ui.add_space(4.0);
                super::scroll::vertical().id_salt("universal_choices").auto_shrink([false, false]).show_rows(ui, 34.0, list.len(), |ui, range| {
                    for (id, label, avatar) in &list[range] {
                        let glyph = if matches!(pick, Pick::Within(Some(_))) { "#" } else { "" };
                        if where_row(ui, t, (glyph != "#").then(|| avatar.clone()), glyph, label, None, Some(picked(&u.scope, *id))).clicked() {
                            match pick {
                                Pick::Within(place) => u.scope.toggle_within(place, *id),
                                Pick::People => toggle(&mut u.scope.people, *id),
                            }
                        }
                    }
                });
            });
        });
        let outside = ctx.cumulative_pass_nr() > u.picked_at
            && ctx.input(|i| i.pointer.any_pressed() && i.pointer.interact_pos().is_some_and(|p| !area.response.rect.contains(p)));
        if !outside {
            u.pick = Some((pick, at, typed));
        }
    }

    /// What can be picked, those picked first.
    fn universal_choices(&self, pick: Pick, q: &str, scope: &Scope) -> Vec<(Id, String, Option<String>)> {
        let fits = |name: &str| q.is_empty() || find(name, q).is_some();
        let person = |u: &discord::model::User| (u.id, crate::streamer::name(u).into_owned(), Some(u.avatar_or_default(64)));
        match pick {
            Pick::Within(Some(g)) => self
                .store
                .channel_rows(g)
                .into_iter()
                .filter_map(|row| match row {
                    crate::store::ChannelRow::Channel { id, name, kind, .. } if channel_kind::is_text(kind) || channel_kind::is_voice(kind) => Some((id, name)),
                    _ => None,
                })
                .filter(|(id, name)| fits(name) && self.store.channels.get(id).is_some_and(|c| !self.store.is_hidden(c)))
                .map(|(id, name)| (id, name.to_string(), None))
                .collect(),
            Pick::Within(None) => {
                let dms = self.store.dm_list();
                dms.iter()
                    .filter_map(|id| self.store.channels.get(id))
                    .map(|c| (c.id, self.store.label(c), c.recipients.first().map(|u| u.avatar_or_default(64))))
                    .filter(|(_, name, _)| fits(name))
                    .collect()
            }
            Pick::People => {
                const MOST: usize = 200;
                // Those picked, you, the people in your DMs, friends, then
                // everyone else RustCord has seen.
                let dms = self.store.dm_list();
                let direct = dms.iter().filter_map(|c| self.store.channels.get(c)).flat_map(|c| &c.recipients).map(|u| u.id);
                let friends = self.store.relationships.values().filter(|r| r.kind == 1).map(|r| r.id);
                let everyone = self.store.users.keys().copied().filter(|_| !q.is_empty());
                let mut seen = std::collections::HashSet::new();
                (scope.people.iter().copied().chain(self.store.me_id()).chain(direct).chain(friends).chain(everyone))
                    .filter(|id| seen.insert(*id))
                    .filter_map(|id| self.store.users.get(&id))
                    .filter(|u| fits(u.display_name()) || fits(&u.username))
                    .take(MOST)
                    .map(person)
                    .collect()
            }
        }
    }
}

fn heading(ui: &mut Ui, t: &Theme, text: &str) {
    let (r, _) = ui.allocate_exact_size(vec2(ui.available_width(), 22.0), Sense::hover());
    ui.painter().text(pos2(r.left() + 6.0, r.center().y), Align2::LEFT_CENTER, text, medium(12.5), t.text_muted);
}

/// A row to tick (or, `on` left out, that opens a list): a picture or
/// `glyph`, a name, how many are picked in it.
fn where_row(ui: &mut Ui, t: &Theme, picture: Option<Option<String>>, glyph: &str, label: &str, picked: Option<usize>, on: Option<bool>) -> egui::Response {
    let (r, resp) = ui.allocate_exact_size(vec2(ui.available_width(), 34.0), Sense::click());
    resp.widget_info(|| match on {
        Some(on) => egui::WidgetInfo::selected(egui::WidgetType::Checkbox, true, on, label),
        None => egui::WidgetInfo::labeled(egui::WidgetType::Button, true, label),
    });
    if resp.hovered() {
        ui.painter().rect_filled(r, 6.0, t.bg_hover);
    }
    let c = pos2(r.left() + 18.0, r.center().y);
    match picture {
        Some(url) => paint_avatar(ui, Rect::from_center_size(c, vec2(22.0, 22.0)), url, label),
        None if glyph == "#" => super::paint_hashtag(ui.painter(), Rect::from_center_size(c, vec2(17.0, 17.0)), t.interactive_normal),
        None => drop(ui.painter().text(c, Align2::CENTER_CENTER, glyph, icon_font(16.0), t.interactive_normal)),
    }
    let mut end = r.right() - 32.0;
    if let Some(n) = picked {
        let n = ui.painter().text(pos2(end, r.center().y), Align2::RIGHT_CENTER, n, medium(12.0), t.accent);
        end = n.left() - 4.0;
    }
    let color = if on == Some(true) || resp.hovered() { t.header_primary } else { t.text_normal };
    line(ui, pos2(r.left() + 34.0, r.center().y), label, medium(14.0), color, end - r.left() - 36.0);
    let end = Rect::from_center_size(pos2(r.right() - 16.0, r.center().y), vec2(16.0, 16.0));
    match on {
        Some(on) => super::guild_menu::paint_check(ui, t, end, on),
        None => super::paint_icon(ui.painter(), end, icon::CHEVRON_SMALL_RIGHT, t.interactive_normal),
    }
    resp.on_hover_cursor(egui::CursorIcon::PointingHand)
}

/// `text` on one line from `pos` (its left end, halfway down), its emoji as
/// pictures, cut off at `width`.
fn line(ui: &Ui, pos: Pos2, text: &str, font: FontId, color: Color32, width: f32) -> Rect {
    let shown = super::elide_emoji_line(ui, text, &font, width, true);
    super::paint_emoji_line(ui, ui.painter(), pos, &shown, font, color, true)
}

/// The same, ending at `pos`.
fn line_right(ui: &Ui, pos: Pos2, text: &str, font: FontId, color: Color32, width: f32) {
    let shown = super::elide_emoji_line(ui, text, &font, width, true);
    let w = super::text_emoji_width(ui, &shown, &font);
    super::paint_emoji_line(ui, ui.painter(), pos - vec2(w, 0.0), &shown, font, color, true);
}

/// A message's line, with what was typed marked.
fn marked_line(ui: &Ui, t: &Theme, pos: Pos2, hit: &Hit, font: FontId, width: f32) {
    // (Right-to-left text isn't drawn piece by piece from the left.)
    let rtl = hit.text.chars().any(|c| ('\u{590}'..='\u{8ff}').contains(&c));
    let Some(m) = hit.marked.clone().filter(|_| !rtl) else {
        line(ui, pos, &hit.text, font, t.text_normal, width);
        return;
    };
    let end = pos.x + width;
    let before = super::paint_emoji_line(ui, ui.painter(), pos, &hit.text[..m.start], font.clone(), t.text_normal, true);
    let x = if m.start == 0 { pos.x } else { before.right() };
    let found = &hit.text[m.clone()];
    let w = super::text_emoji_width(ui, found, &font);
    ui.painter().rect_filled(Rect::from_min_size(pos2(x, pos.y - 9.0), vec2(w, 18.0)), 3.0, t.accent.gamma_multiply(0.45));
    super::paint_emoji_line(ui, ui.painter(), pos2(x, pos.y), found, font.clone(), t.header_primary, true);
    line(ui, pos2(x + w, pos.y), &hit.text[m.end..], font, t.text_normal, (end - x - w).max(0.0));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_match_is_found_whatever_its_case_and_shown_near_the_start() {
        assert_eq!(find("Hello World", "world"), Some(6..11));
        assert_eq!(find("aab", "ab"), Some(1..3));
        assert_eq!(find("CAFÉ au lait", "é a"), Some(3..7));
        assert_eq!(find("Hello", "word"), None);
        assert_eq!(find("Hello", ""), None);
        let (text, marked) = snippet("one\n two   THREE", "three");
        assert_eq!(text, "one two THREE");
        assert_eq!(&text[marked.unwrap()], "THREE");
        let long = format!("{} needle in the hay {}", "straw ".repeat(50), "straw ".repeat(80));
        let (text, marked) = snippet(&long, "needle");
        let marked = marked.unwrap();
        assert_eq!(&text[marked.clone()], "needle");
        assert!(text.starts_with("…straw") && marked.start < 40 && text.chars().count() <= 221);
    }

    #[test]
    fn markdown_goes_and_spoilers_stay_covered() {
        assert_eq!(unmarked("**bold** and ||secret|| ~~no~~"), "bold and ██████ no");
        assert_eq!(unmarked("a || b"), "a  b");
    }

    #[test]
    fn picking_channels_picks_their_server_and_dropping_it_drops_them() {
        let (server, channel, other) = (Some(Id(1)), Id(10), Id(11));
        let mut scope = Scope::default();
        assert!(scope.covers(server, channel) && scope.covers(None, other));
        scope.toggle_within(server, channel);
        assert!(scope.covers(server, channel) && !scope.covers(server, other) && !scope.covers(None, other));
        // The last channel dropped: the whole server again.
        scope.toggle_within(server, channel);
        assert!(scope.covers(server, other) && !scope.covers(None, other));
        scope.toggle_within(server, channel);
        scope.toggle(server);
        assert!(scope == Scope::default());
    }

    #[test]
    fn looking_through_ten_thousand_messages_takes_no_time() {
        let texts: Vec<String> = (0..10_000).map(|i| format!("Message number {i}, about as long as most of them are in a chat")).collect();
        let started = std::time::Instant::now();
        assert_eq!(texts.iter().filter(|t| find(t, "number 9999").is_some()).count(), 1);
        assert!(started.elapsed().as_millis() < 200, "{:?}", started.elapsed());
    }
}
