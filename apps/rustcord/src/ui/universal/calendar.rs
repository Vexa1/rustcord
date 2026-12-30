//! Picking the days a search looks at: a month to click a day in (a second click makes it
//! a span), and the usual spans under it.

use crate::i18n::tr;
use crate::style::{icon, medium, Theme};
use chrono::{Datelike, Days, Months, NaiveDate, Weekday};
use eframe::egui::{self, pos2, vec2, Align2, FontId, Rect, Sense, Ui};

/// The first and the last day.
pub(super) type Span = (NaiveDate, NaiveDate);

pub(super) const WIDTH: f32 = 7.0 * CELL;
const CELL: f32 = 34.0;

pub(super) fn today() -> NaiveDate {
    chrono::Local::now().date_naive()
}

/// After a click on `day`: that day; from one day, all up to it; else anew.
fn clicked(span: Option<Span>, day: NaiveDate) -> Option<Span> {
    match span {
        Some((a, b)) if a == b && a != day => Some((a.min(day), a.max(day))),
        Some((a, b)) if a == b => None,
        _ => Some((day, day)),
    }
}

/// The day the first row of `month` (its first day) starts with.
fn first_shown(month: NaiveDate, week: Weekday) -> NaiveDate {
    let before = (7 + month.weekday().num_days_from_monday() - week.num_days_from_monday()) % 7;
    month.checked_sub_days(Days::new(before.into())).unwrap_or(month)
}

/// Where weeks start on a Sunday, in RustCord's language (the others: Monday).
fn week_start(locale: &str) -> Weekday {
    if matches!(locale, "en-US" | "es-419" | "pt-BR" | "ja" | "ko" | "zh-TW" | "hi" | "th" | "id") { Weekday::Sun } else { Weekday::Mon }
}

pub(super) fn words(span: Span) -> String {
    let word = |d: NaiveDate| crate::dates::format(&d.and_time(chrono::NaiveTime::MIN), crate::dates::Format::ShortMonthDate);
    if span.0 == span.1 { word(span.0) } else { format!("{} – {}", word(span.0), word(span.1)) }
}

/// The calendar, showing `month` (its first day). True once a span under it was picked.
pub(super) fn show(ui: &mut Ui, t: &Theme, month: &mut NaiveDate, span: &mut Option<Span>) -> bool {
    let today = today();
    ui.spacing_mut().item_spacing = vec2(0.0, 0.0);
    let (head, _) = ui.allocate_exact_size(vec2(WIDTH, 30.0), Sense::hover());
    let title = crate::dates::format(&month.and_time(chrono::NaiveTime::MIN), crate::dates::Format::ShortMonthYear);
    ui.painter().text(head.center(), Align2::CENTER_CENTER, title, medium(14.0), t.header_primary);
    let steps = [("«", "Previous year", -12, 0.0), ("", "Previous month", -1, 28.0), ("", "Next month", 1, WIDTH - 56.0), ("»", "Next year", 12, WIDTH - 28.0)];
    for (sign, name, by, x) in steps {
        let r = Rect::from_min_size(pos2(head.left() + x, head.top() + 1.0), vec2(28.0, 28.0));
        let b = ui.interact(r, ui.id().with(name), Sense::click()).on_hover_cursor(egui::CursorIcon::PointingHand);
        b.widget_info(|| egui::WidgetInfo::labeled(egui::WidgetType::Button, true, tr(name)));
        if b.hovered() {
            ui.painter().rect_filled(r, 6.0, t.bg_hover);
        }
        let color = if b.hovered() { t.header_primary } else { t.interactive_normal };
        match sign {
            "" => super::super::paint_icon(ui.painter(), r.shrink(6.0), if by < 0 { icon::CHEVRON_SMALL_LEFT } else { icon::CHEVRON_SMALL_RIGHT }, color),
            sign => drop(ui.painter().text(r.center() - vec2(0.0, 1.0), Align2::CENTER_CENTER, sign, medium(16.0), color)),
        }
        if b.clicked() {
            let moved = if by < 0 { month.checked_sub_months(Months::new(-by as u32)) } else { month.checked_add_months(Months::new(by as u32)) };
            // (Nothing is from before Discord, or from tomorrow.)
            *month = moved.unwrap_or(*month).clamp(NaiveDate::from_ymd_opt(2015, 1, 1).unwrap_or(*month), today.with_day(1).unwrap_or(today));
        }
    }
    let first = first_shown(*month, week_start(crate::i18n::locale()));
    let day = |n: u64| first.checked_add_days(Days::new(n)).unwrap_or(first);
    let (names, _) = ui.allocate_exact_size(vec2(WIDTH, 22.0), Sense::hover());
    for n in 0..7 {
        let at = pos2(names.left() + (n as f32 + 0.5) * CELL, names.center().y);
        ui.painter().text(at, Align2::CENTER_CENTER, crate::dates::weekday_short(&day(n)), FontId::proportional(11.0), t.text_muted);
    }
    for week in 0..6 {
        let (row, _) = ui.allocate_exact_size(vec2(WIDTH, 30.0), Sense::hover());
        for n in 0..7 {
            let d = day(week * 7 + n);
            if d.month() != month.month() || d > today {
                if d.month() == month.month() {
                    let at = pos2(row.left() + (n as f32 + 0.5) * CELL, row.center().y);
                    ui.painter().text(at, Align2::CENTER_CENTER, d.day(), FontId::proportional(13.5), t.interactive_muted);
                }
                continue;
            }
            let cell = Rect::from_min_size(pos2(row.left() + n as f32 * CELL, row.top()), vec2(CELL, 30.0));
            let b = ui.interact(cell, ui.id().with(d), Sense::click()).on_hover_cursor(egui::CursorIcon::PointingHand);
            let on = span.is_some_and(|(a, b)| a <= d && d <= b);
            b.widget_info(|| egui::WidgetInfo::selected(egui::WidgetType::Checkbox, true, on, words((d, d))));
            if on {
                ui.painter().rect_filled(cell.shrink2(vec2(0.0, 1.0)), 6.0, t.accent);
            } else if b.hovered() {
                ui.painter().rect_filled(cell.shrink(1.0), 6.0, t.bg_hover);
            }
            let color = if on { egui::Color32::WHITE } else if d == today { t.accent } else { t.text_normal };
            ui.painter().text(cell.center(), Align2::CENTER_CENTER, d.day(), if d == today { medium(13.5) } else { FontId::proportional(13.5) }, color);
            if b.clicked() {
                *span = clicked(*span, d);
            }
        }
    }
    ui.add_space(6.0);
    let ago = |days| today.checked_sub_days(Days::new(days)).unwrap_or(today);
    let presets = [("Any time", None), ("Today", Some((today, today))), ("Yesterday", Some((ago(1), ago(1)))), ("Last 7 days", Some((ago(6), today))), ("Last 30 days", Some((ago(29), today)))];
    let mut picked = false;
    for (name, preset) in presets {
        let (r, b) = ui.allocate_exact_size(vec2(WIDTH, 28.0), Sense::click());
        b.widget_info(|| egui::WidgetInfo::selected(egui::WidgetType::RadioButton, true, *span == preset, tr(name)));
        if b.hovered() {
            ui.painter().rect_filled(r, 6.0, t.bg_hover);
        }
        let color = if *span == preset { t.header_primary } else { t.text_normal };
        ui.painter().text(pos2(r.left() + 10.0, r.center().y), Align2::LEFT_CENTER, tr(name), medium(13.5), color);
        if b.on_hover_cursor(egui::CursorIcon::PointingHand).clicked() {
            (*span, picked) = (preset, true);
        }
    }
    picked
}

#[cfg(test)]
mod tests {
    use super::*;

    fn day(m: u32, d: u32) -> NaiveDate {
        NaiveDate::from_ymd_opt(2026, m, d).unwrap()
    }

    #[test]
    fn a_second_click_makes_a_span() {
        let one = clicked(None, day(12, 5));
        assert_eq!(one, Some((day(12, 5), day(12, 5))));
        assert_eq!(clicked(one, day(12, 1)), Some((day(12, 1), day(12, 5))));
        assert_eq!(clicked(one, day(12, 5)), None);
        assert_eq!(clicked(Some((day(12, 1), day(12, 5))), day(12, 3)), Some((day(12, 3), day(12, 3))));
    }

    #[test]
    fn a_month_starts_in_its_first_week() {
        // December 2026 starts on a Tuesday, November on a Sunday.
        assert_eq!(first_shown(day(12, 1), Weekday::Mon), day(11, 30));
        assert_eq!(first_shown(day(12, 1), Weekday::Sun), day(11, 29));
        assert_eq!(first_shown(day(11, 1), Weekday::Sun), day(11, 1));
        assert_eq!(first_shown(day(11, 1), Weekday::Mon), day(10, 26));
    }
}
