//! The pages of a search in several places at once. Each place (a server, or your DMs)
//! has results of its own in order of time; they are shown as one list in that order, and
//! asked for only as far as it is looked at.

use super::Place;
use discord::http::SEARCH_PAGE;
use discord::model::Id;

/// Discord is asked about this many places at once.
const AT_ONCE: usize = 2;
/// Discord pages through this many results at most.
const MOST_RESULTS: u32 = 10_000;
/// With several places, a page is reached by going through those before it: at most this
/// many further than what is there.
const REACH: u32 = 8;

struct Stream {
    place: Place,
    /// Where its next page starts.
    next: u32,
    total: u64,
    /// The last result that came: none that is still to come is before it.
    last: Option<Id>,
    asking: bool,
    /// Its first page came (or didn't, for good).
    answered: bool,
    done: bool,
}

pub(super) struct Pages {
    streams: Vec<Stream>,
    /// The oldest result first.
    oldest: bool,
    /// The page the list starts at (0: the first).
    pub start: u32,
    failed: bool,
}

impl Pages {
    /// (`start` other than 0 only with one place.)
    pub fn new(places: impl IntoIterator<Item = Place>, oldest: bool, start: u32) -> Self {
        let streams = places.into_iter().map(|place| Stream { place, next: start * SEARCH_PAGE, total: 0, last: None, asking: false, answered: false, done: false }).collect();
        Self { streams, oldest, start, failed: false }
    }

    pub fn busy(&self) -> bool {
        self.streams.iter().any(|s| s.asking || !s.answered)
    }

    /// Every place has answered once.
    pub fn begun(&self) -> bool {
        self.streams.iter().all(|s| s.answered)
    }

    /// Every place answered, and none with an error.
    pub fn complete(&self) -> bool {
        self.begun() && !self.failed
    }

    pub fn single(&self) -> bool {
        self.streams.len() == 1
    }

    pub fn total(&self) -> u64 {
        self.streams.iter().map(|s| s.total).sum()
    }

    /// Whether `a` comes before `b` in the list.
    fn before(&self, a: Id, b: Id) -> bool {
        if self.oldest { a < b } else { a > b }
    }

    pub fn sort<T>(&self, list: &mut [T], id: impl Fn(&T) -> Id) {
        if self.oldest {
            list.sort_by_key(id);
        } else {
            list.sort_by_key(|x| std::cmp::Reverse(id(x)));
        }
    }

    /// The place whose next page belongs in the list first.
    fn holding(&self) -> Option<usize> {
        let open = self.streams.iter().enumerate().filter(|(_, s)| !s.done);
        open.reduce(|a, b| match (a.1.last, b.1.last) {
            (Some(x), Some(y)) if self.before(y, x) => b,
            (Some(_), None) => b,
            _ => a,
        })
        .map(|(i, _)| i)
    }

    /// How many of `list` (sorted) are where they will stay: a place that has more
    /// could still put some between those after. (All, until each has answered: what
    /// is there shows at once.)
    pub fn ready<T>(&self, list: &[T], id: impl Fn(&T) -> Id) -> usize {
        match self.holding().filter(|_| self.begun()).and_then(|i| self.streams[i].last) {
            Some(edge) => list.partition_point(|x| !self.before(edge, id(x))),
            None => list.len(),
        }
    }

    /// The next to ask, so that `want` results get ready with `ready` there now.
    pub fn ask(&mut self, ready: usize, want: usize) -> Option<(Place, u32)> {
        let asking = self.streams.iter().filter(|s| s.asking).count();
        let i = match self.streams.iter().position(|s| !s.answered && !s.asking) {
            Some(i) if asking < AT_ONCE => i,
            Some(_) => return None,
            None if asking == 0 && ready < want => self.holding()?,
            None => return None,
        };
        self.streams[i].asking = true;
        Some((self.streams[i].place, self.streams[i].next))
    }

    /// A page of `place` came: how many results it has in all, and the page's last.
    pub fn came(&mut self, place: Place, offset: u32, total: u64, last: Option<Id>) {
        let Some(s) = self.streams.iter_mut().find(|s| s.place == place && s.next == offset && s.asking) else { return };
        s.next += SEARCH_PAGE;
        (s.asking, s.answered, s.total) = (false, true, total);
        s.done = last.is_none() || u64::from(s.next) >= total || s.next >= MOST_RESULTS;
        s.last = last.or(s.last);
    }

    pub fn failed(&mut self, place: Place) {
        self.failed = true;
        if let Some(s) = self.streams.iter_mut().find(|s| s.place == place) {
            (s.asking, s.answered, s.done) = (false, true, true);
        }
    }

    /// The pages to pick from, and whether there are more than those.
    pub fn count(&self, ready: usize) -> (u32, bool) {
        let all = self.total().div_ceil(u64::from(SEARCH_PAGE)).min(u64::from(u32::MAX)) as u32;
        let here = self.start + (ready as u32).div_ceil(SEARCH_PAGE);
        let reach = if self.single() { MOST_RESULTS / SEARCH_PAGE } else { here + REACH };
        (all.min(reach).max(here), all > reach)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Two places with results at these times, asked until `want` are ready.
    fn listed(a: &[u64], b: &[u64], oldest: bool, want: usize) -> (Vec<u64>, usize) {
        let place = |n: u64| Some(Id(n));
        let mut pages = Pages::new([place(1), place(2)], oldest, 0);
        let (mut list, mut asked) = (Vec::<Id>::new(), 0);
        while let Some((at, offset)) = pages.ask(pages.ready(&list, |x| *x), want) {
            asked += 1;
            let mut all: Vec<Id> = if at == place(1) { a } else { b }.iter().map(|n| Id(*n)).collect();
            pages.sort(&mut all, |x| *x);
            let page: Vec<Id> = all.iter().skip(offset as usize).take(SEARCH_PAGE as usize).copied().collect();
            pages.came(at, offset, all.len() as u64, page.last().copied());
            list.extend(page);
            pages.sort(&mut list, |x| *x);
        }
        assert!(!pages.busy());
        let ready = pages.ready(&list, |x| *x);
        (list[..ready].iter().map(|id| id.0).collect(), asked)
    }

    #[test]
    fn several_places_make_one_list_in_order() {
        // One busy place, one quiet one.
        let busy: Vec<u64> = (1000..1100).collect();
        let quiet = [5, 400, 1050, 1099];
        let mut all: Vec<u64> = busy.iter().chain(&quiet).copied().collect();
        all.sort_unstable();
        // The oldest first: the quiet place's come before all of the busy one's.
        let (got, asked) = listed(&busy, &quiet, true, 25);
        assert_eq!((&got[..25], asked), (&all[..25], 2));
        all.reverse();
        // The newest: only as many requests as pages looked at.
        let (got, asked) = listed(&busy, &quiet, false, 25);
        assert_eq!((&got[..25], asked), (&all[..25], 2));
        let (got, asked) = listed(&busy, &quiet, false, 60);
        assert_eq!((&got[..60], asked), (&all[..60], 4));
        // To the end: nothing is missing.
        assert_eq!(listed(&busy, &quiet, false, 1000).0, all);
    }

    #[test]
    fn pages_go_as_far_as_they_can_be_reached() {
        let mut one = Pages::new([None], false, 7);
        assert_eq!(one.ask(0, 25), Some((None, 175)));
        assert_eq!(one.ask(0, 25), None);
        one.came(None, 175, 5000, Some(Id(9)));
        assert_eq!(one.count(25), (200, false));
        let mut two = Pages::new([None, Some(Id(1))], false, 0);
        while let Some((place, offset)) = two.ask(0, 0) {
            two.came(place, offset, 5000, Some(Id(9)));
        }
        assert_eq!(two.count(25), (9, true));
        // One that can't be searched doesn't hold the others up.
        two.failed(None);
        assert!(two.begun() && !two.complete());
        assert_eq!(two.ask(0, 25), Some((Some(Id(1)), 25)));
    }
}
