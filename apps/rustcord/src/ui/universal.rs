//! Search Everywhere (Ctrl/Cmd + Shift + F): one search over your servers and
//! DMs. The left side picks where (a right-click on a server, or on Direct
//! Messages, picks channels or DMs there) and whose messages.
//!
//! Names and the messages already in memory are found as you type, without
//! asking Discord anything. Once the typing rests ([`REST`]), or at Enter,
//! Discord's own message search is asked: once
//! for each place, two at a time and never more than [`MOST_PLACES`], each
//! place's results showing as they come. Further pages are asked for when
//! the list is scrolled to them, or one is picked at the bottom.

mod calendar;
mod pages;

use super::paint_avatar;
use super::switcher::{Found, Index, Mode};
use crate::app::RustCord;
use crate::backend::Command;
use crate::i18n::{tr, trf};
use crate::style::{bold_font, icon, icon_font, medium, Theme, POPOUT_SHADOW};
use discord::http::{SearchQuery, SearchSort, SEARCH_PAGE};
use discord::model::{channel_kind, Id, Message};
use eframe::egui::{self, pos2, vec2, Align2, Color32, FontId, Frame, Key, Margin, Order, Pos2, Rect, Rounding, Sense, Stroke, TextEdit, Ui};
use chrono::{Datelike, NaiveDate};
use pages::Pages;
use std::collections::HashMap;
use std::ops::Range;

/// The places one search asks at most: with more servers than this, those
/// something happened in last (your DMs always count).
const MOST_PLACES: usize = 10;
/// Names shown above the messages.
const MOST_NAMES: usize = 6;
/// Messages in memory shown before Discord is asked.
const MOST_LOCAL: usize = 100;
const LEFT: f32 = 236.0;
/// Discord is asked this long (seconds) after the last letter: a word typed
/// through is one search, not one for each letter.
const REST: f64 = 0.3;
/// One letter finds everything: Discord is only asked for it at Enter.
const LEAST: usize = 2;
/// A row's height: a name's, and a message's.
const NAME_ROW: f32 = 40.0;
const HIT_ROW: f32 = 58.0;
const PAGE: usize = SEARCH_PAGE as usize;

/// What a message can be asked to have: the button, and the names Discord's
/// search has for it.
const KINDS: [(&str, &[&str]); 4] = [("Media", &["image", "video"]), ("Links", &["link"]), ("Files", &["file"]), ("Audio", &["sound"])];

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
    /// Only messages with one of these ([`KINDS`]).
    kinds: [bool; KINDS.len()],
    /// Only from these days.
    days: Option<calendar::Span>,
    /// The first message comes first, not the latest.
    first: bool,
}

impl Scope {
    /// Whether anything but the place narrows it down: there is something to
    /// look for without a word typed.
    fn narrowed(&self) -> bool {
        !self.people.is_empty() || self.kinds.contains(&true) || self.days.is_some()
    }

    /// The same places and people?
    fn same_places(&self, other: &Self) -> bool {
        (&self.places, &self.within, &self.people) == (&other.places, &other.within, &other.people)
    }

    fn has(&self) -> impl Iterator<Item = &'static str> + '_ {
        KINDS.iter().zip(self.kinds).filter(|(_, on)| *on).flat_map(|((_, names), _)| names.iter().copied())
    }

    /// The IDs messages of the days picked are from, and end before.
    fn ids(&self) -> (Option<Id>, Option<Id>) {
        let Some((from, to)) = self.days else { return (None, None) };
        (super::search::day_start(from), to.succ_opt().and_then(super::search::day_start))
    }

    fn fits(&self, m: &Message) -> bool {
        let (from, until) = self.ids();
        (self.people.is_empty() || self.people.contains(&m.author.id))
            && (!self.kinds.contains(&true) || self.has().any(|what| has(m, what)))
            && from.is_none_or(|id| m.id >= id)
            && until.is_none_or(|id| m.id < id)
    }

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

/// Whether a message has what Discord's search calls `what`.
pub fn has(m: &Message, what: &str) -> bool {
    let embed = |kinds: &[&str]| m.embeds.iter().any(|e| e.kind.as_deref().is_some_and(|k| kinds.contains(&k)));
    let video = |a: &discord::model::Attachment| crate::video_player::is_video(&a.filename, a.content_type.as_deref());
    match what {
        "image" => m.attachments.iter().any(|a| a.is_image()) || embed(&["image", "gifv"]),
        "video" => m.attachments.iter().any(video) || embed(&["video"]),
        "sound" => m.attachments.iter().any(|a| crate::audio::is_audio(&a.filename, a.content_type.as_deref())),
        "file" => !m.attachments.is_empty(),
        "link" => m.content.contains("https://") || m.content.contains("http://"),
        _ => false,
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
    /// Its picture, made small.
    thumb: Option<String>,
    /// All it says, for finding more of it as the typing goes on.
    all: String,
    /// From memory: Discord didn't name it (yet).
    local: bool,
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
    /// Its number: answers to an earlier one are dropped.
    number: u64,
    places: Vec<Place>,
    pages: Pages,
    /// This many results are to be there.
    want: usize,
    /// The result to scroll to once it is.
    goto: Option<usize>,
    failed: Vec<String>,
    /// Servers left out (see [`MOST_PLACES`]).
    left_out: usize,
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
    /// The calendar: where, and the month it shows (its first day).
    calendar: Option<(Pos2, NaiveDate)>,
    index: Option<Index>,
    /// What `names` and `hits` were made for.
    asked: Option<(String, Scope)>,
    names: Vec<Name>,
    hits: Vec<Hit>,
    run: Option<Run>,
    sel: usize,
    runs: u64,
    /// Enter came along with the last letters: it counts once they are looked for.
    entered: bool,
    /// When Discord is to be asked.
    due: Option<f64>,
    /// The page scrolled to (from 1).
    page: u32,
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

/// Adds to `hits` those of `before` that `q` is in as well.
fn keep_found(hits: &mut Vec<Hit>, before: Vec<Hit>, q: &str, first: bool) {
    let there: std::collections::HashSet<Id> = hits.iter().map(|h| h.msg).collect();
    hits.extend(before.into_iter().filter(|h| !there.contains(&h.msg) && find(&h.all, q).is_some()).map(|h| {
        let (text, marked) = snippet(&h.all, q);
        Hit { text, marked, local: true, ..h }
    }));
    hits.sort_unstable_by_key(|h| h.msg);
    if !first {
        hits.reverse();
    }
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
        let all = unmarked(&self.named_mentions(m, &m.content));
        let (text, marked) = snippet(&all, q);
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
            thumb: super::forum::thumbnail(m, 88, self.sensitive_mask(m), self.store.age.scan_version).filter(|(_, scan)| *scan == crate::sensitive::Scan::Clear).map(|(url, _)| url),
            all,
            local: true,
        }
    }

    /// The names and the messages in memory that match, newest first.
    fn universal_local(&self, u: &mut Universal, q: &str) {
        u.names.clear();
        u.hits.clear();
        if q.is_empty() && !u.scope.narrowed() {
            return;
        }
        if !q.is_empty() && !u.scope.narrowed() {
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
            if u.scope.places.is_empty() {
                self.universal_strangers(&mut u.names, q);
            }
        }
        let mut found: Vec<&Message> = Vec::new();
        for (channel, cm) in self.store.messages.iter() {
            if !u.scope.covers(self.place_of(*channel), *channel) {
                continue;
            }
            let fits = |m: &&Message| u.scope.fits(m) && (q.is_empty() || find(&m.content, q).is_some());
            if u.scope.first {
                found.extend(cm.list.iter().filter(fits).take(MOST_LOCAL));
            } else {
                found.extend(cm.list.iter().rev().filter(fits).take(MOST_LOCAL));
            }
        }
        found.sort_unstable_by_key(|m| m.id);
        if !u.scope.first {
            found.reverse();
        }
        u.hits = found.into_iter().take(MOST_LOCAL).map(|m| self.hit(m, q)).collect();
    }

    /// People who are neither friends nor in a DM with you, below those: a
    /// click opens a DM with them just the same.
    fn universal_strangers(&self, names: &mut Vec<Name>, q: &str) {
        let me = self.store.me_id();
        let known: std::collections::HashSet<Id> = (self.store.channels.values().filter(|c| c.kind == channel_kind::DM).filter_map(|c| c.recipients.first()).map(|u| u.id))
            .chain(self.store.relationships.values().filter(|r| r.kind == 1).map(|r| r.id))
            .collect();
        let starts = |name: &str| find(name, q).is_some_and(|at| at.start == 0);
        let found = self.store.users.values().filter(|u| Some(u.id) != me && !known.contains(&u.id) && (starts(u.display_name()) || starts(&u.username)));
        let mut found: Vec<&discord::model::User> = found.collect();
        found.sort_unstable_by_key(|u| (u.display_name().len(), u.id));
        names.extend(found.into_iter().take(MOST_NAMES.saturating_sub(names.len())).filter_map(|u| self.universal_name(Found::Friend(u.id))));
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
    fn universal_run(&self, u: &mut Universal) {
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
        self.universal_start(u, places, left_out, 0);
    }

    /// Ask from page `start` (0: the first) on. (Another only with one place.)
    fn universal_start(&self, u: &mut Universal, places: Vec<Place>, left_out: usize, start: u32) {
        u.runs += 1;
        u.due = None;
        if start > 0 {
            u.hits.clear();
        }
        u.page = start + 1;
        u.run = Some(Run {
            // (As typed, its case kept.)
            query: u.query.trim().to_string(),
            number: u.runs,
            pages: Pages::new(places.iter().copied(), u.scope.first, start),
            places,
            want: PAGE,
            goto: (start > 0).then_some(0),
            failed: Vec::new(),
            left_out,
        });
        self.universal_ask(u);
    }

    fn universal_ask(&self, u: &mut Universal) {
        let Some(run) = &mut u.run else { return };
        while let Some((place, offset)) = run.pages.ask(run.pages.ready(&u.hits, |h| h.msg), run.want) {
            let (min_id, max_id) = u.scope.ids();
            let filters = SearchQuery {
                content: run.query.clone(),
                author_id: u.scope.people.clone(),
                has: u.scope.has().map(str::to_string).collect(),
                channel_id: u.scope.within.get(&place).cloned().unwrap_or_default(),
                min_id,
                max_id,
                sort: if u.scope.first { SearchSort::Oldest } else { SearchSort::Newest },
                offset,
                ..Default::default()
            };
            self.backend.send(Command::SearchPlace { run: run.number, place, filters });
        }
    }

    pub fn universal_found(&mut self, number: u64, place: Place, offset: u32, result: Result<(u64, Vec<Message>), String>) {
        let Some(mut u) = self.universal.take() else { return };
        if let Some(run) = u.run.as_mut().filter(|r| r.number == number) {
            match result {
                Ok((total, found)) => {
                    let ids = found.iter().map(|m| m.id);
                    run.pages.came(place, offset, total, if u.scope.first { ids.max() } else { ids.min() });
                    let q = run.query.to_lowercase();
                    let there: HashMap<Id, usize> = u.hits.iter().enumerate().map(|(i, h)| (h.msg, i)).collect();
                    // (The demo answers every place with all it has.)
                    for m in found.iter().filter(|m| !self.demo || u.scope.covers(self.place_of(m.channel_id), m.channel_id)) {
                        match there.get(&m.id) {
                            Some(i) => u.hits[*i].local = false,
                            None => u.hits.push(Hit { local: false, ..self.hit(m, &q) }),
                        }
                    }
                }
                Err(e) => {
                    run.pages.failed(place);
                    run.failed.push(e);
                }
            }
            // Discord's list is the whole one now: what is only in memory (its search
            // goes by whole words) would shift the pages.
            if run.pages.complete() {
                u.hits.retain(|h| !h.local);
            }
            run.pages.sort(&mut u.hits, |h| h.msg);
            self.universal_ask(&mut u);
        }
        self.universal = Some(u);
        self.ctx.request_repaint();
    }

    /// Go to `page` (from 1): there already, a scroll away, or to be asked for.
    fn universal_page(&self, u: &mut Universal, page: u32) {
        let Some(run) = &mut u.run else { return };
        let ready = run.pages.ready(&u.hits, |h| h.msg);
        let row = (page - 1).checked_sub(run.pages.start).map(|p| p as usize * PAGE);
        match row {
            Some(row) if row < ready || !run.pages.single() || row == ready => {
                run.want = run.want.max(row + PAGE);
                run.goto = Some(row);
                self.universal_ask(u);
            }
            _ => {
                let (places, left_out) = (std::mem::take(&mut run.places), run.left_out);
                self.universal_start(u, places, left_out, page - 1);
            }
        }
    }

    pub fn universal_ui(&mut self, ctx: &egui::Context) {
        let Some(mut u) = self.universal.take() else { return };
        let t = self.theme.clone();
        let screen = ctx.screen_rect();
        let mut close = false;
        let fresh = ctx.cumulative_pass_nr() <= u.opened + 1;
        egui::Area::new(egui::Id::new("universal_dim")).order(Order::Foreground).fixed_pos(screen.min).show(ctx, |ui| {
            let r = ui.allocate_exact_size(screen.size(), Sense::click()).1;
            // (Nothing is darkened: a click beside the window just closes it.)
            close |= super::pressed_with_mouse(&r) && u.pick.is_none() && u.calendar.is_none() && !fresh;
        });
        if ctx.input_mut(|i| i.consume_key(egui::Modifiers::NONE, Key::Escape)) {
            // (The list on top goes first.)
            close |= u.pick.take().is_none() && u.calendar.take().is_none();
        }

        // Found again when the text or the places change, not each frame.
        let q = u.query.trim().to_lowercase();
        if !u.asked.as_ref().is_some_and(|(asked, scope)| *asked == q && *scope == u.scope) {
            // What Discord found for the shorter word and still fits stays meanwhile.
            let longer = u.asked.as_ref().is_some_and(|(asked, scope)| *scope == u.scope && !asked.is_empty() && q.starts_with(asked.as_str()));
            let before = if longer { std::mem::take(&mut u.hits) } else { Vec::new() };
            // (Another filter or order is one click: no waiting for the next.)
            let rest = if u.asked.as_ref().is_some_and(|(asked, scope)| *asked == q && scope.same_places(&u.scope)) { 0.0 } else { REST };
            u.due = (q.chars().count() >= LEAST || (q.is_empty() && u.scope.narrowed())).then(|| ctx.input(|i| i.time) + rest);
            if u.asked.as_ref().is_none_or(|(_, scope)| *scope != u.scope) {
                u.index = None;
            }
            (u.sel, u.run) = (0, None);
            self.universal_local(&mut u, &q);
            keep_found(&mut u.hits, before, &q, u.scope.first);
            u.asked = Some((q.clone(), u.scope.clone()));
        }
        if let Some(due) = u.due {
            let left = due - ctx.input(|i| i.time);
            if left <= 0.0 {
                self.universal_run(&mut u);
            } else {
                ctx.request_repaint_after(std::time::Duration::from_secs_f64(left));
            }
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
        go = self.universal_pick(ctx, &t, &mut u).or(go);
        universal_calendar(ctx, &t, &mut u);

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
        // (Not while a page's number is typed at the bottom.)
        if fresh || (u.pick.is_none() && ui.memory(|m| m.focused().is_none())) {
            typed.request_focus();
        }
        ui.add_space(8.0);

        self.universal_filters(ui, t, u);
        ui.add_space(6.0);

        let can_ask = !q.is_empty() || u.scope.narrowed();
        // The rows the arrow keys go through: names, messages.
        let ready = u.run.as_ref().map_or(u.hits.len(), |run| run.pages.ready(&u.hits, |h| h.msg));
        let names = u.names.len();
        let rows = names + ready;
        let (up, down, enter) = match typed.has_focus() || typed.lost_focus() {
            false => (false, false, false),
            true => ui.input(|i| (i.key_pressed(Key::ArrowUp), i.key_pressed(Key::ArrowDown), i.key_pressed(Key::Enter))),
        };
        let settled = u.query.trim().to_lowercase() == q;
        if enter && !settled {
            u.entered = true;
            ui.ctx().request_repaint();
        }
        let enter = settled && (enter || std::mem::take(&mut u.entered));
        if down {
            u.sel += 1;
        }
        if up {
            u.sel = u.sel.saturating_sub(1);
        }
        u.sel = u.sel.min(rows.saturating_sub(1));
        let (sel, moved) = (u.sel, up || down);
        // Enter before Discord was asked: now. After that: what is picked.
        let asks = enter && can_ask && u.run.is_none();
        let mut chosen = enter.then_some(sel).filter(|_| rows > 0 && !asks);
        if asks {
            self.universal_run(u);
        }

        if !can_ask {
            let (r, _) = ui.allocate_exact_size(ui.available_size(), Sense::hover());
            ui.painter().text(r.center() - vec2(0.0, 34.0), Align2::CENTER_CENTER, icon::SEARCH, icon_font(40.0), t.interactive_muted);
            ui.painter().text(r.center() + vec2(0.0, 12.0), Align2::CENTER_CENTER, tr("Search everywhere at once"), bold_font(16.0), t.header_primary);
            ui.painter().text(r.center() + vec2(0.0, 36.0), Align2::CENTER_CENTER, tr("Pick servers, channels or people on the left to narrow it down."), FontId::proportional(13.0), t.text_muted);
            return;
        }
        let mut goto = None;
        // The first or latest there is, not just the first found so far.
        let mut badge = None;
        let mut pages = (1, false);
        let (r, _) = ui.allocate_exact_size(vec2(ui.available_width(), 24.0), Sense::hover());
        if let Some(run) = &mut u.run {
            let mut status = if run.pages.begun() { trf("{count} results", &[("count", &run.pages.total())]) } else { tr("Searching…").to_string() };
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
            goto = run.goto.take_if(|row| *row < ready || !run.pages.busy()).filter(|_| ready > 0);
            badge = (run.pages.start == 0 && run.pages.complete()).then(|| if u.scope.first { tr("First") } else { tr("Latest") });
            pages = run.pages.count(ready);
        } else {
            let status = if u.due.is_some() { tr("Searching…") } else { tr("Press Enter to search all messages") };
            line(ui, pos2(r.left() + 6.0, r.center().y), status, FontId::proportional(12.5), t.text_muted, r.width() - 12.0);
        }
        let paged = pages.0 > 1;
        let head = names as f32 * NAME_ROW;
        let mut area = super::scroll::vertical().id_salt("universal_rows").auto_shrink([false, false]);
        if paged {
            area = area.max_height((ui.available_height() - 44.0).max(HIT_ROW));
        }
        if let Some(row) = goto {
            // (The first page with the names above it.)
            area = area.vertical_scroll_offset(if row == 0 { 0.0 } else { head + row as f32 * HIT_ROW });
        }
        let shown = area.show(ui, |ui| {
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
            for (i, name) in u.names.iter().enumerate() {
                let Some(r) = row(ui, i, NAME_ROW) else { continue };
                let av = Rect::from_center_size(pos2(r.left() + 20.0, r.center().y), vec2(24.0, 24.0));
                match (&name.avatar, name.glyph, name.to) {
                    (None, "", Found::Channel(_)) => super::paint_hashtag(ui.painter(), av.shrink(3.0), t.text_muted),
                    (None, glyph, Found::Channel(_)) => drop(ui.painter().text(av.center(), Align2::CENTER_CENTER, glyph, icon_font(18.0), t.text_muted)),
                    (avatar, ..) => paint_avatar(ui, av, avatar.clone(), &name.label),
                }
                line(ui, pos2(r.left() + 40.0, r.center().y), &name.label, medium(15.0), t.header_primary, r.width() * 0.6);
                line_right(ui, pos2(r.right() - 12.0, r.center().y), &name.sub, FontId::proportional(12.0), t.text_muted, r.width() * 0.3);
            }
            for (i, hit) in u.hits[..ready].iter().enumerate() {
                let Some(mut r) = row(ui, names + i, HIT_ROW) else { continue };
                if let Some(url) = &hit.thumb {
                    let picture = Rect::from_center_size(pos2(r.right() - 32.0, r.center().y), vec2(44.0, 44.0));
                    ui.painter().rect_filled(picture, 6.0, crate::style::overlay(0.12));
                    super::paint_cover(ui, picture, url, Rounding::same(6.0));
                    r.max.x -= 52.0;
                }
                paint_avatar(ui, Rect::from_center_size(pos2(r.left() + 24.0, r.center().y), vec2(32.0, 32.0)), Some(hit.avatar.clone()), &hit.who);
                let x = r.left() + 50.0;
                let who = line(ui, pos2(x, r.top() + 19.0), &hit.who, medium(14.5), t.header_primary, r.width() * 0.3);
                let mut time = ui.painter().text(pos2(who.right() + 8.0, r.top() + 20.0), Align2::LEFT_CENTER, &hit.time, FontId::proportional(11.5), t.text_muted);
                if let Some(badge) = badge.filter(|_| i == 0) {
                    let text = ui.painter().layout_no_wrap(badge.to_string(), medium(11.0), Color32::WHITE);
                    time = Rect::from_min_size(pos2(time.right() + 8.0, r.top() + 11.0), text.size() + vec2(12.0, 4.0));
                    ui.painter().rect_filled(time, 8.0, t.accent);
                    ui.painter().galley(time.min + vec2(6.0, 2.0), text, Color32::WHITE);
                }
                line_right(ui, pos2(r.right() - 12.0, r.top() + 19.0), &hit.place, FontId::proportional(12.0), t.text_muted, (r.right() - 24.0 - time.right()).max(20.0));
                marked_line(ui, t, pos2(x, r.top() + 40.0), hit, FontId::proportional(14.5), r.right() - 12.0 - x);
            }
            let busy = u.run.as_ref().is_some_and(|run| run.pages.busy());
            if busy {
                let (r, _) = ui.allocate_exact_size(vec2(ui.available_width(), NAME_ROW), Sense::hover());
                if ui.is_rect_visible(r) {
                    egui::Spinner::new().size(18.0).color(t.text_muted).paint_at(ui, Rect::from_center_size(r.center(), vec2(18.0, 18.0)));
                }
            }
            if names + ready == 0 && u.run.is_some() && !busy {
                ui.add_space(60.0);
                let (r, _) = ui.allocate_exact_size(vec2(ui.available_width(), 30.0), Sense::hover());
                ui.painter().text(r.center(), Align2::CENTER_CENTER, tr("Nothing found."), FontId::proportional(15.0), t.text_muted);
            }
        });
        if let Some(run) = u.run.as_mut().filter(|run| run.pages.begun()) {
            let (top, height) = (shown.state.offset.y, shown.inner_rect.height());
            // More, well before the list's end comes into view.
            let last = ((top + height - head) / HIT_ROW).max(0.0) as usize;
            if last + PAGE / 2 > ready {
                run.want = run.want.max(ready + 1);
            }
            let at = if top + height >= shown.content_size.y - 1.0 { ready.saturating_sub(1) } else { ((top + height / 2.0 - head) / HIT_ROW).max(0.0) as usize };
            u.page = run.pages.start + (at / PAGE) as u32 + 1;
        }
        self.universal_ask(u);
        if paged {
            ui.add_space(6.0);
            if let Some(page) = super::members::pager(ui, t, u.page.min(pages.0), pages.0, pages.1) {
                self.universal_page(u, page);
            }
        }
        let Some(at) = chosen else { return };
        if at < names {
            *go = Some(u.names[at].to);
        } else if let Some(hit) = u.hits.get(at - names) {
            *jump = Some((hit.channel, hit.msg));
        }
    }

    /// The row under the search box: what messages have, from when, and which
    /// come first.
    fn universal_filters(&self, ui: &mut Ui, t: &Theme, u: &mut Universal) {
        let (bar, _) = ui.allocate_exact_size(vec2(ui.available_width(), 28.0), Sense::hover());
        let mut x = bar.left();
        for (i, (name, _)) in KINDS.iter().enumerate() {
            let r = chip(ui, t, pos2(x, bar.top()), None, tr(name), u.scope.kinds[i]);
            if r.clicked() {
                u.scope.kinds[i] ^= true;
            }
            x = r.rect.right() + 6.0;
        }
        let days = u.scope.days.map_or_else(|| tr("Any time").to_string(), calendar::words);
        let r = chip(ui, t, pos2(x, bar.top()), Some(icon::CALENDAR), &days, u.scope.days.is_some());
        if r.clicked() && u.calendar.take().is_none() {
            let day = u.scope.days.map_or_else(calendar::today, |(_, to)| to);
            u.calendar = Some((r.rect.left_bottom() + vec2(0.0, 6.0), day.with_day(1).unwrap_or(day)));
            u.picked_at = ui.ctx().cumulative_pass_nr();
        }
        // From the right: which end of time the list starts at.
        let mut right = bar.right();
        for (name, first) in [(tr("First"), true), (tr("Latest"), false)] {
            let w = chip_width(ui, None, name);
            let tip = if first { tr("The first time it was said comes first") } else { tr("The last time it was said comes first") };
            if chip(ui, t, pos2(right - w, bar.top()), None, name, u.scope.first == first).on_hover_text(tip).clicked() {
                u.scope.first = first;
            }
            right -= w + 6.0;
        }
    }

    /// The list a right-click opens: channels, DMs or people, with a field to
    /// find one. The box beside a person or a DM picks it, the name opens the
    /// DM: that is returned.
    fn universal_pick(&self, ctx: &egui::Context, t: &Theme, u: &mut Universal) -> Option<Found> {
        let (pick, at, mut typed) = u.pick.take()?;
        let me = self.store.me_id();
        let mut open = None;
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
                        let row = where_row(ui, t, (glyph != "#").then(|| avatar.clone()), glyph, label, None, Some(picked(&u.scope, *id)));
                        // What the name opens. (You have no DM with yourself.)
                        let to = match pick {
                            Pick::People => Some(Found::Friend(*id)).filter(|_| Some(*id) != me),
                            Pick::Within(None) => Some(Found::Channel(*id)),
                            Pick::Within(Some(_)) => None,
                        };
                        let mut row = row;
                        if let Some(to) = to {
                            let name = row.rect.with_max_x(row.rect.right() - 34.0);
                            let b = ui.interact(name, ui.id().with(("open", id)), Sense::click()).on_hover_cursor(egui::CursorIcon::PointingHand);
                            b.widget_info(|| egui::WidgetInfo::labeled(egui::WidgetType::Button, true, label));
                            if b.hovered() {
                                let r = Rect::from_center_size(pos2(name.right() - 14.0, name.center().y), vec2(28.0, 28.0));
                                ui.painter().rect_filled(r, 6.0, t.surface_high);
                                ui.painter().text(r.center(), Align2::CENTER_CENTER, icon::MESSAGE, icon_font(16.0), t.header_primary);
                            }
                            if b.clicked() {
                                open = Some(to);
                            }
                            row = row.on_hover_text(tr("Only search here"));
                        }
                        if row.clicked() {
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
        if !outside && open.is_none() {
            u.pick = Some((pick, at, typed));
        }
        open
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

/// The calendar under the date button, while it is open.
fn universal_calendar(ctx: &egui::Context, t: &Theme, u: &mut Universal) {
    let Some((at, mut month)) = u.calendar.take() else { return };
    let mut picked = false;
    let area = egui::Area::new(egui::Id::new("universal_calendar")).order(Order::Tooltip).fixed_pos(at).constrain_to(ctx.screen_rect().shrink(8.0)).show(ctx, |ui| {
        Frame::none().fill(t.surface_high).rounding(8.0).stroke(Stroke::new(1.0_f32, super::modal_border(t))).shadow(POPOUT_SHADOW).inner_margin(Margin::same(10.0)).show(ui, |ui| {
            ui.set_width(calendar::WIDTH);
            picked = calendar::show(ui, t, &mut month, &mut u.scope.days);
        });
    });
    let outside = ctx.cumulative_pass_nr() > u.picked_at && ctx.input(|i| i.pointer.any_pressed() && i.pointer.interact_pos().is_some_and(|p| !area.response.rect.contains(p)));
    if !outside && !picked {
        u.calendar = Some((at, month));
    }
}

fn chip_width(ui: &Ui, glyph: Option<&str>, label: &str) -> f32 {
    ui.painter().layout_no_wrap(label.to_string(), medium(13.0), Color32::WHITE).size().x + 22.0 + if glyph.is_some() { 20.0 } else { 0.0 }
}

/// A filter to switch on and off, 28 px high, from `at`.
fn chip(ui: &Ui, t: &Theme, at: Pos2, glyph: Option<&str>, label: &str, on: bool) -> egui::Response {
    let r = Rect::from_min_size(at, vec2(chip_width(ui, glyph, label), 28.0));
    let resp = ui.interact(r, ui.id().with(("chip", glyph, if glyph.is_some() { "" } else { label })), Sense::click());
    resp.widget_info(|| egui::WidgetInfo::selected(egui::WidgetType::Checkbox, true, on, label));
    let (fill, edge) = if on { (t.accent, t.accent) } else { (if resp.hovered() { t.bg_hover } else { Color32::TRANSPARENT }, t.border_subtle) };
    let color = if on { Color32::WHITE } else { t.text_normal };
    ui.painter().rect(r, 14.0, fill, Stroke::new(1.0_f32, edge));
    if let Some(glyph) = glyph {
        ui.painter().text(pos2(r.left() + 19.0, r.center().y), Align2::CENTER_CENTER, glyph, icon_font(14.0), color);
    }
    ui.painter().text(pos2(r.right() - 11.0, r.center().y), Align2::RIGHT_CENTER, label, medium(13.0), color);
    resp.on_hover_cursor(egui::CursorIcon::PointingHand)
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
    fn typing_on_keeps_what_still_fits() {
        let hit = |id: u64, all: &str| Hit { channel: Id(1), msg: Id(id), who: String::new(), avatar: String::new(), place: String::new(), time: "".into(), text: all.into(), marked: None, thumb: None, all: all.into(), local: false };
        let mut hits = vec![hit(9, "hello there")];
        keep_found(&mut hits, vec![hit(10, "say hello"), hit(9, "hello there"), hit(8, "help")], "hello", false);
        assert_eq!(hits.iter().map(|h| h.msg.0).collect::<Vec<_>>(), [10, 9]);
        assert_eq!(hits[0].marked, Some(4..9));
        assert!(hits[0].local, "until Discord names it again");
    }

    #[test]
    fn media_and_days_narrow_messages_down() {
        let message = |id: u64, v: serde_json::Value| {
            let mut m = serde_json::json!({ "id": id.to_string(), "channel_id": "1", "content": "see https://example.com", "timestamp": "2026-12-05T12:00:00Z", "author": { "id": "7", "username": "a" } });
            m["attachments"] = v;
            serde_json::from_value::<Message>(m).unwrap()
        };
        let day = NaiveDate::from_ymd_opt(2026, 12, 5).unwrap();
        let start = super::super::search::day_start(day).unwrap().0;
        let picture = message(start + 5, serde_json::json!([{ "id": "3", "filename": "a.png", "url": "", "proxy_url": "", "size": 1 }]));
        let words = message(start - 1, serde_json::json!([]));
        let media = Scope { kinds: [true, false, false, false], ..Default::default() };
        assert!(media.fits(&picture) && !media.fits(&words) && media.narrowed());
        assert_eq!(media.has().collect::<Vec<_>>(), ["image", "video"]);
        let links = Scope { kinds: [false, true, false, false], ..Default::default() };
        assert!(links.fits(&words));
        let that_day = Scope { days: Some((day, day)), ..Default::default() };
        assert!(that_day.fits(&picture) && !that_day.fits(&words));
        assert!(that_day.same_places(&media) && !Scope::default().narrowed());
    }

    #[test]
    fn looking_through_ten_thousand_messages_takes_no_time() {
        let texts: Vec<String> = (0..10_000).map(|i| format!("Message number {i}, about as long as most of them are in a chat")).collect();
        let started = std::time::Instant::now();
        assert_eq!(texts.iter().filter(|t| find(t, "number 9999").is_some()).count(), 1);
        assert!(started.elapsed().as_millis() < 200, "{:?}", started.elapsed());
    }
}
