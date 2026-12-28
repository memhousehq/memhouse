// SPDX-License-Identifier: Apache-2.0
//! Which dates of an extracted fact stand (G38). The extractor names a date and copies the
//! user's words behind it; here the date is worked out from those words again, by rules, and
//! only what the rules arrive at is kept. A model's reading of "last week" is never taken on
//! trust: a date that differs is corrected, and where the words name no exact time ("a few
//! weeks ago", "last summer") the fact carries the words themselves and no date.
//!
//! The relative phrases are those of the language packs. Dates written in a fact's text are
//! read in the English forms the extraction prompt asks for.

use crate::lang::{Pack, Unit};
use crate::query::EventDate;
use chrono::{DateTime, Datelike, Duration, Months, NaiveDate, Utc, Weekday};
use once_cell::sync::Lazy;
use regex::Regex;

/// A run of days a phrase names, first and last.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Range {
    pub start: NaiveDate,
    pub end: NaiveDate,
}

impl Range {
    fn day(d: NaiveDate) -> Range {
        Range { start: d, end: d }
    }
    fn week(d: NaiveDate) -> Range {
        let monday = d - Duration::days(d.weekday().num_days_from_monday() as i64);
        Range { start: monday, end: monday + Duration::days(6) }
    }
    fn month(d: NaiveDate) -> Option<Range> {
        let start = d.with_day(1)?;
        Some(Range { start, end: start.checked_add_months(Months::new(1))? - Duration::days(1) })
    }
    fn year(y: i32) -> Option<Range> {
        Some(Range { start: NaiveDate::from_ymd_opt(y, 1, 1)?, end: NaiveDate::from_ymd_opt(y, 12, 31)? })
    }
    fn len(&self) -> i64 {
        (self.end - self.start).num_days() + 1
    }
    pub fn holds(&self, other: &Range) -> bool {
        self.start <= other.start && other.end <= self.end
    }
    pub fn meets(&self, other: &Range) -> bool {
        self.start <= other.end && other.start <= self.end
    }
    /// Whether the extractor's date is this time: it names a week or a weekend by the Monday
    /// its week begins with.
    pub fn agrees(&self, given: &Range) -> bool {
        let by_monday = given.len() == 1 && given.start.weekday() == Weekday::Mon && (2..=7).contains(&self.len());
        self.meets(given) || (by_monday && Range::week(given.start).holds(self))
    }
    /// As stored in the metadata: a day, a month, a year, or "first/last".
    pub fn stamp(&self) -> String {
        EventDate { phrase: String::new(), start: self.start, end: self.end }.stamp()
    }
    /// Read "2023-07-14", "2023-07" or "2023".
    pub fn parse(s: &str) -> Option<Range> {
        let s = s.trim();
        match s.len() {
            10 => NaiveDate::parse_from_str(s, "%Y-%m-%d").ok().map(Range::day),
            7 => NaiveDate::parse_from_str(&format!("{s}-01"), "%Y-%m-%d").ok().and_then(Range::month),
            4 => s.parse().ok().and_then(Range::year),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Sort {
    /// A date by its name: "3 May", "in June", "2021".
    Named,
    Weekday,
    /// Anything counted from the day it was said.
    Relative,
}

/// A time a text names, read as one that is past or as one to come.
#[derive(Debug, Clone, Copy)]
struct Time {
    range: Range,
    ahead: bool,
    sort: Sort,
    /// Where the phrase is in the lower-case text.
    at: (usize, usize),
}

/// A date the user, or a reply, named.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Known {
    pub range: Range,
    /// Said with its year, which leaves nothing to work out.
    pub whole: bool,
    /// Said as no exact time: "around 3 May", "before 3 May".
    pub loose: bool,
}

const MONTH: &str = "jan(?:uary)?|feb(?:ruary)?|mar(?:ch)?|apr(?:il)?|may|june?|july?|aug(?:ust)?|sept?(?:ember)?|oct(?:ober)?|nov(?:ember)?|dec(?:ember)?";
const WEEKDAY: &str = "monday|tuesday|wednesday|thursday|friday|saturday|sunday";
const COUNT: &str = r"\d{1,3}|an?|one|two|three|four|five|six|seven|eight|nine|ten|eleven|twelve";

fn re(pattern: &str) -> Regex {
    Regex::new(&format!("(?i){pattern}")).expect("valid regex")
}

static DAY_MONTH: Lazy<Regex> = Lazy::new(|| re(&format!(r"\b(\d{{1,2}})(?:st|nd|rd|th)?(?: of)? ({MONTH})\b\.?(?:,? (\d{{4}})\b)?")));
static MONTH_DAY: Lazy<Regex> = Lazy::new(|| re(&format!(r"\b({MONTH})\.? (?:the )?(\d{{1,2}})(?:st|nd|rd|th)?\b(?:,? (\d{{4}})\b)?")));
/// "June 15th to 25th", "10-14 May".
static MONTH_DAYS: Lazy<Regex> = Lazy::new(|| {
    re(&format!(r"\b(?:from )?({MONTH})\.? (\d{{1,2}})(?:st|nd|rd|th)? ?(?:-|–|to|until|through) ?(?:({MONTH})\.? )?(\d{{1,2}})(?:st|nd|rd|th)?\b(?:,? (\d{{4}})\b)?"))
});
static DAYS_MONTH: Lazy<Regex> = Lazy::new(|| {
    re(&format!(r"\b(?:from )?(?:the )?(\d{{1,2}})(?:st|nd|rd|th)? ?(?:-|–|to|until|through) ?(?:the )?(\d{{1,2}})(?:st|nd|rd|th)?(?: of)? ({MONTH})\b\.?(?:,? (\d{{4}})\b)?"))
});
/// Days with a name and the same date everywhere.
static FEAST: Lazy<Regex> =
    Lazy::new(|| re(r"\b(?:(valentine['’]?s day)|(new year['’]?s eve)|(new year['’]?s day)|(christmas eve)|(christmas(?: day)?)|(halloween)|(st\.? patrick['’]?s day))\b"));
static MONTH_YEAR: Lazy<Regex> = Lazy::new(|| re(&format!(r"\b({MONTH})\.?(?: of)?,? (\d{{4}})\b")));
static ISO: Lazy<Regex> = Lazy::new(|| re(r"\b(\d{4})-(\d{2})(?:-(\d{2}))?\b"));
static SLASHED: Lazy<Regex> = Lazy::new(|| re(r"\b(\d{1,2})/(\d{1,2})(?:/(\d{4}|\d{2}))?\b"));
static MONTH_SLASH: Lazy<Regex> = Lazy::new(|| re(r"\b(\d{1,2})/((?:19|20)\d{2})\b"));
/// Between the two ends of a time: "3 June to 5 June".
static JOINS: Lazy<Regex> = Lazy::new(|| re(r"^ ?(?:to|until|till|through|-|–) ?(?:the )?$"));
static AND: Lazy<Regex> = Lazy::new(|| re(r"^ ?(?:to|until|till|through|and|or|&|-|–) ?(?:the |on )?$"));
static FEW: Lazy<Regex> = Lazy::new(|| re(r"^[^.,;\n\S]*(?:[^.,;\s]+\s+){0,3}$"));
static YEAR: Lazy<Regex> = Lazy::new(|| re(r"\b((?:18|19|20)\d{2})(s)?\b"));
static ORDINAL: Lazy<Regex> = Lazy::new(|| re(r"\bon the (\d{1,2})(?:st|nd|rd|th)(?:$|\s*[,.;:!?)\n]|\s+of (?:this|last|next) month)"));
static DAY_BEFORE: Lazy<Regex> = Lazy::new(|| re(r"\b(?:the )?day (before yesterday|after tomorrow)\b"));
static TODAY: Lazy<Regex> = Lazy::new(|| re(r"\b(?:today|tonight|this (?:morning|afternoon|evening))\b"));
static TOMORROW: Lazy<Regex> = Lazy::new(|| re(r"\btomorrow\b"));
static LAST_NIGHT: Lazy<Regex> = Lazy::new(|| re(r"\blast night\b"));
static ON_WEEKDAY: Lazy<Regex> = Lazy::new(|| re(&format!(r"\b(?:(last|this past|past|this|this coming|coming|next) )?({WEEKDAY})\b")));
static WEEKEND: Lazy<Regex> = Lazy::new(|| re(r"\b(last|this past|past|this coming|this|next|the|over the|on the) weekend\b"));
static AGO_DAYS: Lazy<Regex> = Lazy::new(|| re(&format!(r"\b({COUNT}) (weekend|{WEEKDAY})s? ago\b")));
static NEXT: Lazy<Regex> = Lazy::new(|| re(r"\b(?:next|upcoming) (week|month|year)\b"));
/// The day after the fourth Thursday of November; its sales run for longer.
static BLACK_FRIDAY: Lazy<Regex> = Lazy::new(|| re(r"\bblack friday\b(?: (sales?|deals?|week|season))?"));
static IN_UNITS: Lazy<Regex> = Lazy::new(|| re(&format!(r"\b(in|within) (?:(the next) )?({COUNT}) (day|week|month|year)s?\b")));
static WITHIN: Lazy<Regex> = Lazy::new(|| re(&format!(r"\b(?:the )?(?:next|coming) ({COUNT}) (day|week|month|year)s?\b")));

/// Words that make a phrase mean something else than the time in it ("the week before last
/// Friday", "every Monday", "about two weeks ago").
static TURNS: Lazy<Regex> = Lazy::new(|| {
    re(
        r"\b(?:before|after|for|from|until|till|through|between|to|or|every|each|most|about|around|approximately|roughly|almost|nearly|over (?:a|an|one|two|three)|under|more than|less than|at least|or so|ish|other|not)\b",
    )
});
/// "The last week of May" is no last week.
static PART_OF: Lazy<Regex> = Lazy::new(|| re(r"\b(?:week|weekend|days?|half|end|part|quarter) (?:of|in)\b"));

/// The year a date ends with: "3 mars 2021", "3 de marzo de 2021".
static YEAR_AFTER: Lazy<Regex> = Lazy::new(|| re(r"^[ \t,.]*(?:(\p{L}+)[ \t]+)?((?:18|19|20|21)\d{2})\b"));

fn month_number(name: &str) -> Option<u32> {
    let short = name.to_lowercase().chars().take(3).collect::<String>();
    ["jan", "feb", "mar", "apr", "may", "jun", "jul", "aug", "sep", "oct", "nov", "dec"].iter().position(|m| *m == short).map(|i| i as u32 + 1)
}

fn weekday_of(name: &str) -> Option<Weekday> {
    name.to_lowercase().parse().ok()
}

fn count(word: &str) -> Option<i64> {
    const WORDS: [&str; 12] = ["one", "two", "three", "four", "five", "six", "seven", "eight", "nine", "ten", "eleven", "twelve"];
    match word {
        "a" | "an" => Some(1),
        w => w.parse().ok().or_else(|| WORDS.iter().position(|x| *x == w).map(|i| i as i64 + 1)),
    }
}

/// The times `text` names, as said on `today`: with the phrases of the pack, and with the
/// further ones of English where the pack is English.
fn times(pack: &Pack, text: &str, said: DateTime<Utc>) -> Vec<Time> {
    let t = text.to_lowercase();
    let today = said.date_naive();
    let rules = &pack.time;
    let mut out: Vec<Time> = vec![];
    let mut add = |range: Option<Range>, ahead: bool, sort: Sort, at: std::ops::Range<usize>| {
        if let Some(range) = range.filter(|r| r.start <= r.end) {
            out.push(Time { range, ahead, sort, at: (at.start, at.end) });
        }
    };
    let ymd = NaiveDate::from_ymd_opt;
    let days = |n: i64| Duration::days(n);
    let num = |c: &regex::Captures, i: usize| c.get(i).and_then(|m| m.as_str().parse::<u32>().ok());
    let english = pack.code() == "en";
    let mut dated: Vec<(usize, usize)> = vec![];
    if english {
        // (first month, first day, last month, last day, year)
        let one_month = DAYS_MONTH.captures_iter(&t).map(|c| (month_number(&c[3]), num(&c, 1), month_number(&c[3]), num(&c, 2), num(&c, 4), c.get(0).unwrap()));
        let named_first = MONTH_DAYS
            .captures_iter(&t)
            .map(|c| (month_number(&c[1]), num(&c, 2), c.get(3).map_or(month_number(&c[1]), |m| month_number(m.as_str())), num(&c, 4), num(&c, 5), c.get(0).unwrap()));
        for (m1, d1, m2, d2, y, m) in one_month.chain(named_first) {
            let (Some(m1), Some(d1), Some(m2), Some(d2)) = (m1, d1, m2, d2) else { continue };
            if dated.iter().any(|(s, e)| m.start() < *e && *s < m.end()) {
                continue;
            }
            let to = |y: i32| Some(Range { start: ymd(y, m1, d1)?, end: ymd(y + i32::from(m2 < m1), m2, d2)? }).filter(|r| r.start <= r.end);
            let Some(now) = to(y.map_or(today.year(), |y| y as i32)) else { continue };
            dated.push((m.start(), m.end()));
            match y {
                Some(_) => add(Some(now), now.end > today, Sort::Named, m.range()),
                None => {
                    add(if now.end <= today { Some(now) } else { to(today.year() - 1) }, false, Sort::Named, m.range());
                    add(if now.end >= today { Some(now) } else { to(today.year() + 1) }, true, Sort::Named, m.range());
                }
            }
        }
    }
    let taken = |m: &regex::Match, dated: &[(usize, usize)]| dated.iter().any(|(s, e)| m.start() < *e && *s < m.end());
    // A day or a month without a year is the latest one, or the next.
    let yearless = |month: u32, day: Option<u32>, ahead: bool| -> Option<Range> {
        (0..5).find_map(|i| {
            let y = if ahead { today.year() + i } else { today.year() - i };
            let r = match day {
                Some(d) => Range::day(ymd(y, month, d)?),
                None => Range::month(ymd(y, month, 1)?)?,
            };
            (if ahead { r.end >= today } else { r.start <= today }).then_some(r)
        })
    };
    let mut named = |month: Option<u32>, day: Option<u32>, year: Option<i32>, at: std::ops::Range<usize>| {
        let Some(month) = month else { return };
        match year {
            Some(y) => {
                let r = match day {
                    Some(d) => ymd(y, month, d).map(Range::day),
                    None => ymd(y, month, 1).and_then(Range::month),
                };
                if let Some(r) = r {
                    add(Some(r), r.end > today, Sort::Named, at.clone());
                    if r.start <= today && r.end > today {
                        add(Some(r), false, Sort::Named, at);
                    }
                }
            }
            None => {
                add(yearless(month, day, false), false, Sort::Named, at.clone());
                add(yearless(month, day, true), true, Sort::Named, at);
            }
        }
    };
    for c in ISO.captures_iter(&t) {
        let m = c.get(0).expect("the match");
        dated.push((m.start(), m.end()));
        named(num(&c, 2).filter(|m| (1..=12).contains(m)), num(&c, 3), num(&c, 1).map(|y| y as i32), m.range());
    }
    if english {
        for c in FEAST.captures_iter(&t) {
            let (month, day) = [(2, 14), (12, 31), (1, 1), (12, 24), (12, 25), (10, 31), (3, 17)][(1..8).position(|i| c.get(i).is_some()).unwrap_or(0)];
            named(Some(month), Some(day), None, c.get(0).unwrap().range());
        }
        for c in BLACK_FRIDAY.captures_iter(&t) {
            let friday = |y: i32| NaiveDate::from_weekday_of_month_opt(y, 11, Weekday::Thu, 4).map(|d| d + days(1));
            let m = c.get(0).unwrap();
            for ahead in [false, true] {
                let day = (0..2).find_map(|i| friday(if ahead { today.year() + i } else { today.year() - i }).filter(|d| if ahead { *d >= today } else { *d <= today }));
                named(Some(11), day.filter(|_| c.get(1).is_none()).map(|d| d.day()), day.map(|d| d.year()), m.range());
            }
        }
        for c in DAY_MONTH.captures_iter(&t).filter(|c| !taken(&c.get(0).unwrap(), &dated)).collect::<Vec<_>>() {
            dated.push((c.get(0).unwrap().start(), c.get(0).unwrap().end()));
            named(month_number(&c[2]), num(&c, 1), num(&c, 3).map(|y| y as i32), c.get(0).unwrap().range());
        }
        for c in MONTH_DAY.captures_iter(&t) {
            let m = c.get(0).unwrap();
            // "7 june 20 people": the day before the month is the one meant.
            if taken(&m, &dated) {
                continue;
            }
            dated.push((m.start(), m.end()));
            named(month_number(&c[1]), num(&c, 2), num(&c, 3).map(|y| y as i32), m.range());
        }
        for c in MONTH_YEAR.captures_iter(&t) {
            let m = c.get(0).unwrap();
            if !taken(&m, &dated) {
                dated.push((m.start(), m.end()));
                named(month_number(&c[1]), None, num(&c, 2).map(|y| y as i32), m.range());
            }
        }
        for c in MONTH_SLASH.captures_iter(&t).filter(|c| !t[..c.get(0).unwrap().start()].ends_with('/')) {
            let m = c.get(0).unwrap();
            dated.push((m.start(), m.end()));
            named(num(&c, 1).filter(|m| (1..=12).contains(m)), None, num(&c, 2).map(|y| y as i32), m.range());
        }
        for c in SLASHED.captures_iter(&t) {
            let m = c.get(0).unwrap();
            if taken(&m, &dated) {
                continue;
            }
            let (Some(a), Some(b)) = (num(&c, 1), num(&c, 2)) else { continue };
            let year = num(&c, 3).map(|y| match y as i32 {
                y if y >= 100 => y,
                y if 2000 + y > today.year() + 20 => 1900 + y,
                y => 2000 + y,
            });
            // Month first or day first: both are readings.
            for (month, day) in [(a, b), (b, a)] {
                if (1..=12).contains(&month) {
                    named(Some(month), Some(day), year, m.range());
                }
            }
        }
    }
    if let Some(tp) = &rules.in_month {
        for c in tp.re.captures_iter(&t) {
            let m = c.get(0).unwrap();
            if taken(&m, &dated) {
                continue;
            }
            let day = tp.get(&c, 'd').and_then(|d| d.parse().ok());
            // A year right after it.
            let year = YEAR_AFTER.captures(&t[m.end()..]).filter(|c| c.get(1).is_none_or(|w| rules.beside(w.as_str())));
            // The date ends with it, so what is read beside the date is what follows the year.
            let end = m.end() + year.as_ref().map_or(0, |c| c[0].len());
            dated.push((m.start(), end));
            named(tp.get(&c, 'm').and_then(|s| rules.month(s)), day, year.and_then(|c| c[2].parse().ok()), m.start()..end);
        }
    }
    for c in YEAR.captures_iter(&t) {
        let m = c.get(0).unwrap();
        let Some(y) = c[1].parse::<i32>().ok().filter(|_| !taken(&m, &dated)) else { continue };
        let r = match c.get(2) {
            Some(_) if y % 10 == 0 => Range::year(y).zip(Range::year(y + 9)).map(|(a, b)| Range { start: a.start, end: b.end }),
            _ => Range::year(y),
        };
        add(r, y > today.year(), Sort::Named, m.range());
        if y == today.year() {
            add(r, true, Sort::Named, m.range());
        }
    }
    // What was said about the past, by the pack.
    for d in crate::query::event_dates(pack, &t, said) {
        let Some(s) = t.find(&d.phrase) else { continue };
        if english && DAY_BEFORE.find_iter(&t).any(|m| m.start() <= s && s < m.end()) {
            continue;
        }
        let m = Regex::new(&regex::escape(&d.phrase)).ok();
        if let Some(m) = m.as_ref().and_then(|r| r.find_at(&t, s)) {
            // Cut at today by the rule; the calendar's whole month or year is what is meant.
            let sort = if rules.last_weekday.as_ref().is_some_and(|tp| tp.re.is_match(&d.phrase)) && d.day().is_some() { Sort::Weekday } else { Sort::Relative };
            add(Some(Range { start: d.start, end: d.end }), false, sort, m.range());
        }
    }
    if let Some(tp) = &rules.this {
        for c in tp.re.captures_iter(&t) {
            let whole = match tp.get(&c, 'u').and_then(|s| rules.unit(s)) {
                Some(Unit::Week) => Some(Range::week(today)),
                Some(Unit::Month) => Range::month(today),
                Some(Unit::Year) => Range::year(today.year()),
                _ => None,
            };
            let m = c.get(0).unwrap();
            // A week so far; a month or a year is named whole, as "2023-05" is.
            add(whole.map(|r| if r.len() == 7 { Range { end: today, ..r } } else { r }), false, Sort::Relative, m.range());
            add(whole.map(|r| Range { start: today, ..r }), true, Sort::Relative, m.range());
            // At its end, "this week" may be the one that starts.
            if english && today.weekday().num_days_from_monday() >= 5 && whole.is_some_and(|r| r.len() == 7) {
                add(Some(Range::week(today + days(7))), true, Sort::Relative, m.range());
            }
        }
    }
    if !english {
        return out;
    }
    let shift = |n: i64, unit: &str| -> Option<Range> {
        match unit {
            "day" => Some(Range::day(today.checked_add_signed(Duration::try_days(n)?)?)),
            "week" => Some(Range::week(today.checked_add_signed(Duration::try_weeks(n)?)?)),
            "month" => Range::month(today.checked_add_months(Months::new(n as u32))?),
            _ => Range::year(today.year() + n as i32),
        }
    };
    for m in TODAY.find_iter(&t) {
        add(Some(Range::day(today)), false, Sort::Relative, m.range());
        add(Some(Range::day(today)), true, Sort::Relative, m.range());
    }
    for m in LAST_NIGHT.find_iter(&t) {
        add(Some(Range::day(today - days(1))), false, Sort::Relative, m.range());
    }
    for c in DAY_BEFORE.captures_iter(&t) {
        let ahead = c[1].starts_with('a');
        add(Some(Range::day(today + days(if ahead { 2 } else { -2 }))), ahead, Sort::Relative, c.get(0).unwrap().range());
    }
    for m in TOMORROW.find_iter(&t) {
        if !t[..m.start()].ends_with("day after ") {
            add(Some(Range::day(today + days(1))), true, Sort::Relative, m.range());
        }
    }
    for c in ORDINAL.captures_iter(&t) {
        let Some(d) = num(&c, 1) else { continue };
        let first = today.with_day(1).expect("a first day");
        let m = c.get(1).unwrap();
        let past = (0..3).find_map(|i| first.checked_sub_months(Months::new(i))?.with_day(d).filter(|x| *x <= today));
        let next = (0..3).find_map(|i| first.checked_add_months(Months::new(i))?.with_day(d).filter(|x| *x >= today));
        add(past.map(Range::day), false, Sort::Named, m.range());
        add(next.map(Range::day), true, Sort::Named, m.range());
    }
    for c in ON_WEEKDAY.captures_iter(&t) {
        let (m, Some(wd)) = (c.get(0).unwrap(), weekday_of(&c[2])) else { continue };
        // A feast, or no Saturday in particular.
        if ["black ", "good ", "cyber ", "ash ", " a ", " one ", " some ", "every "].iter().any(|f| format!(" {}", &t[..m.start()]).ends_with(f)) {
            continue;
        }
        let lead = c.get(1).map(|l| l.as_str()).unwrap_or_default();
        let back = (today.weekday().num_days_from_monday() as i64 - wd.num_days_from_monday() as i64).rem_euclid(7);
        let on = |n: i64| Some(Range::day(today + days(n)));
        match lead {
            "last" | "this past" | "past" => add(on(-(if back == 0 { 7 } else { back })), false, Sort::Weekday, m.range()),
            // This week's or the one after: people mean either.
            "next" => {
                add(on(7 - back), true, Sort::Weekday, m.range());
                add(on(14 - back), true, Sort::Weekday, m.range());
            }
            // Said on that very weekday, a bare "Saturday" is today or a week away.
            "" if back == 0 => {}
            "this" if back == 0 => {
                add(on(0), false, Sort::Weekday, m.range());
                add(on(0), true, Sort::Weekday, m.range());
            }
            _ => {
                if !lead.ends_with("coming") {
                    add(on(-back), false, Sort::Weekday, m.range());
                }
                add(on(7 - back), true, Sort::Weekday, m.range());
            }
        }
    }
    let from_monday = today.weekday().num_days_from_monday() as i64;
    let weekend = |n: i64| {
        let sat = today + days(5 - from_monday + 7 * n);
        Some(Range { start: sat, end: sat + days(1) })
    };
    // The latest one that has begun.
    let latest = if from_monday >= 5 { 0 } else { -1 };
    for c in WEEKEND.captures_iter(&t) {
        let m = c.get(0).unwrap();
        match &c[1] {
            // The pack reads these.
            "last" | "this past" => {}
            "next" => {
                add(weekend(0), true, Sort::Relative, m.range());
                add(weekend(1), true, Sort::Relative, m.range());
            }
            "this coming" => add(weekend(0), true, Sort::Relative, m.range()),
            lead => {
                // Said on a Sunday, "this weekend" is the one that ends or the next.
                if lead == "this" && from_monday >= 5 {
                    add(weekend(1), true, Sort::Relative, m.range());
                }
                if lead != "this" || from_monday >= 5 || from_monday == 0 {
                    add(weekend(latest).map(|r| Range { end: r.end.min(today), ..r }), false, Sort::Relative, m.range());
                }
                add(weekend(0), true, Sort::Relative, m.range());
            }
        }
    }
    for c in AGO_DAYS.captures_iter(&t) {
        let Some(n) = count(&c[1]).filter(|n| (1..=60).contains(n)) else { continue };
        let m = c.get(0).unwrap();
        match weekday_of(&c[2]) {
            Some(wd) => {
                let back = (from_monday - wd.num_days_from_monday() as i64).rem_euclid(7);
                add(Some(Range::day(today - days(if back == 0 { 7 } else { back } + 7 * (n - 1)))), false, Sort::Relative, m.range());
            }
            None => add(weekend(-n), false, Sort::Relative, m.range()),
        }
    }
    for c in NEXT.captures_iter(&t) {
        add(shift(1, &c[1]), true, Sort::Relative, c.get(0).unwrap().range());
    }
    for c in IN_UNITS.captures_iter(&t) {
        let Some(n) = count(&c[3]) else { continue };
        let to = shift(n, &c[4]);
        // "Within two days" is any time until then.
        add(if c.get(2).is_some() || &c[1] == "within" { to.map(|r| Range { start: today, end: r.end }) } else { to }, true, Sort::Relative, c.get(0).unwrap().range());
    }
    for c in WITHIN.captures_iter(&t) {
        let to = count(&c[1]).and_then(|n| shift(n, &c[2]));
        add(to.map(|r| Range { start: today, end: r.end }), true, Sort::Relative, c.get(0).unwrap().range());
    }
    out
}

/// Whether nothing but a word that joins them is between two times, the first one first.
fn joined(t: &str, a: &Time, b: &Time, by: &Regex) -> bool {
    a.at.1 <= b.at.0 && t.get(a.at.1..b.at.0).is_some_and(|w| by.is_match(w))
}

/// "From 3 June to 5 June", "Jan 2015 - May 2017": the whole time, when a quotation says no more.
fn from_to(t: &str, found: &[Time], ahead: bool) -> Option<Range> {
    let named = || found.iter().filter(|f| f.sort == Sort::Named && f.ahead == ahead);
    let (a, b) = named().find_map(|a| named().find(|b| joined(t, a, b, &JOINS)).map(|b| (a, b)))?;
    let around = format!("{} {}", t.get(..a.at.0)?, t.get(b.at.1..)?);
    let bare = around.split(|c: char| !c.is_alphanumeric()).filter(|w| !w.is_empty()).all(|w| ["from", "over", "during", "in", "on", "the"].contains(&w));
    (bare && a.range.len() <= 366 && a.range.start <= b.range.end).then_some(Range { start: a.range.start, end: b.range.end })
}

/// What a quotation can mean as a time that is past, or as one to come, and whether that is
/// beyond doubt: a phrase counted from the day it was said is, but "on the 10th" may be of a
/// month named before it. Nothing when the words name no exact time, or say something about
/// one that the rules do not read ("the week before").
fn readings(pack: &Pack, quote: &str, said: DateTime<Utc>, ahead: bool) -> (Vec<Range>, bool) {
    let none = (vec![], false);
    let t = quote.to_lowercase();
    let mut found = times(pack, &t, said);
    // What is left of the quotation beside the times in it.
    let mut rest: String = t.char_indices().map(|(i, c)| if found.iter().any(|f| f.at.0 <= i && i < f.at.1) { ' ' } else { c }).collect();
    rest = rest.split_whitespace().collect::<Vec<_>>().join(" ");
    let english = pack.code() == "en";
    if english {
        if let Some(whole) = from_to(&t, &found, ahead) {
            return (vec![whole], false);
        }
        if TURNS.is_match(&rest) {
            return none;
        }
        if PART_OF.is_match(&t) {
            found.retain(|f| f.sort == Sort::Named);
        }
    } else if rest.split(|c: char| !c.is_alphanumeric()).any(|w| !w.is_empty() && !pack.time.beside(w)) {
        return none;
    }
    let period = found.iter().find(|f| f.sort == Sort::Relative && f.ahead == ahead).map(|f| f.range);
    if let Some(period) = period.filter(|_| english) {
        // "Tuesday last week", "last month, on the 15th": the day of that week or month,
        // whichever one the day alone would be.
        let weekdays: Vec<Weekday> = ON_WEEKDAY.captures_iter(&t).filter_map(|c| weekday_of(&c[2])).collect();
        let ordinals: Vec<u32> = ORDINAL.captures_iter(&t).filter_map(|c| c[1].parse().ok()).collect();
        let days = |fits: &dyn Fn(NaiveDate) -> bool| (0..period.len()).map(|n| period.start + Duration::days(n)).filter(|d| fits(*d)).map(Range::day).collect::<Vec<_>>();
        match (weekdays.as_slice(), ordinals.as_slice()) {
            ([], []) => {}
            ([wd], []) if period.len() <= 7 => return (days(&|d| d.weekday() == *wd), true),
            ([], [n]) if period.len() <= 31 => return (days(&|d| d.day() == *n), true),
            _ => return none,
        }
    }
    // "Earlier in February, on the 8th".
    if let (true, Some(c)) = (english, ORDINAL.captures(&t)) {
        let months = found.iter().filter(|f| f.sort == Sort::Named && f.ahead == ahead && (28..=31).contains(&f.range.len()));
        let days: Vec<Range> = months.filter_map(|f| f.range.start.with_day(c[1].parse().ok()?)).map(Range::day).collect();
        if !days.is_empty() {
            return (days, false);
        }
    }
    if found.iter().any(|f| f.sort == Sort::Named) {
        // "Saturday, April 17th" is the 17th; "in May 2023" is not all of 2023. What is left has
        // to be one date, however often it is said and read: "3 June and 5 June" is neither. In
        // English two dates with more said between them may be of two things, and the
        // extractor's date tells which is meant.
        found.retain(|f| f.sort == Sort::Named);
        let shortest = found.iter().map(|f| f.range.len()).min().unwrap_or(1);
        found.retain(|f| f.range.len() == shortest);
        let same = |a: &Time, b: &Time| a.at.0 < b.at.1 && b.at.0 < a.at.1;
        let one = |a: &Time, b: &Time| found.iter().any(|x| same(x, a) && found.iter().any(|y| same(y, b) && y.range == x.range));
        if found.iter().any(|a| found.iter().any(|b| !one(a, b) && (!english || joined(&t, a, b, &AND)))) {
            return none;
        }
    }
    let sure = found.iter().all(|f| f.sort == Sort::Relative);
    let mut out: Vec<Range> = vec![];
    for f in found.iter().filter(|f| f.ahead == ahead) {
        if !out.contains(&f.range) {
            out.push(f.range);
        }
    }
    (out, sure)
}

/// The time the user's words name, given the date the extractor worked out from them: the
/// reading that agrees with that date, or, when none does, the only one there is if it is
/// beyond doubt. Nothing when the words name no exact time or leave a choice.
pub(crate) fn resolve(pack: &Pack, quote: &str, given: Range, said: DateTime<Utc>, ahead: bool) -> Option<Range> {
    let (all, sure) = readings(pack, quote, said, ahead);
    let fits = all.iter().filter(|r| r.agrees(&given)).min_by_key(|r| r.len());
    match (fits, all.as_slice()) {
        (Some(r), _) => Some(*r),
        (None, [only]) if sure => Some(*only),
        _ => None,
    }
}

/// The time the words name when it can only be one that is past, and is the one the extractor
/// gave: "since I saw it last month", quoted for something still planned.
pub(crate) fn only_past(pack: &Pack, quote: &str, given: Range, said: DateTime<Utc>) -> Option<Range> {
    if !readings(pack, quote, said, true).0.is_empty() {
        return None;
    }
    readings(pack, quote, said, false).0.into_iter().filter(|r| r.agrees(&given)).min_by_key(|r| r.len())
}

/// Whether a quotation says something about when, so that it can stand where a date stood.
pub(crate) fn tells_when(pack: &Pack, quote: &str) -> bool {
    static WHEN: Lazy<Regex> = Lazy::new(|| {
        re(&format!(
            r"\d|\b(?:ago|(?:day|week|weekend|month|year|decade|season|semester|night|morning|evening|afternoon|hour|holiday|summer|winter|spring|autumn|birthday)s?|fall|{WEEKDAY}|{MONTH}|today|tonight|yesterday|tomorrow|recently|lately|soon|earlier|later|eve|christmas|easter|thanksgiving|halloween)\b"
        ))
    });
    WHEN.is_match(quote) || quote.to_lowercase().split(|c: char| !c.is_alphanumeric()).any(|w| !w.is_empty() && pack.time.of_time(w))
}

/// Whether a word beside a time in lower-case `text` makes it no exact one: "around 3 May",
/// "shortly before the 3rd of May", "3 May or so".
fn loose(pack: &Pack, text: &str, at: (usize, usize)) -> bool {
    let (Some(before), Some(after)) = (text.get(..at.0), text.get(at.1..)) else { return false };
    let ends = |c: char| matches!(c, '.' | ',' | ';' | ':' | '!' | '?' | '(' | ')' | '\n');
    let split = |c: char| !c.is_alphanumeric();
    let before = before.rsplit(ends).next().unwrap_or_default();
    let mut left = before.rsplit(split).filter(|w| !w.is_empty()).skip_while(|w| pack.time.beside(w));
    if left.next().is_some_and(|w| pack.time.loose(w)) {
        return true;
    }
    let after = after.split(ends).next().unwrap_or_default();
    let mut right = after.split(split).filter(|w| !w.is_empty());
    match (right.next(), right.next()) {
        // "On 3 May before lunch" is on 3 May, and "am 3. Mai nach Berlin" on that day too:
        // the word is of what follows it. "3 May approximately" and "3 mars environ" are not.
        (Some(w), next) => pack.time.loose_after(w) || (next.is_none() && pack.time.loose(w)) || (w == "or" && next == Some("so") && pack.code() == "en"),
        _ => false,
    }
}

/// Every time a user's message names, in any reading; of a reply only the dates it names.
pub(crate) fn named_in(pack: &Pack, text: &str, said: DateTime<Utc>, reply: bool) -> Vec<Known> {
    let lower = text.to_lowercase();
    let whole = |t: &Time| t.sort == Sort::Named && lower.get(t.at.0..t.at.1).is_some_and(|p| YEAR.is_match(p));
    let known = |t: Time| Known { range: t.range, whole: whole(&t), loose: loose(pack, &lower, t.at) };
    times(pack, text, said).into_iter().filter(|t| !reply || t.sort == Sort::Named).map(known).collect()
}

/// A date the user said by its name, which needs no quotation: an exact one, and no end of a
/// longer time ("3 June to 5 June").
pub(crate) fn stated(pack: &Pack, text: &str, given: Range, said: DateTime<Utc>, ahead: bool) -> Option<Range> {
    let lower = text.to_lowercase();
    let all: Vec<Time> = times(pack, text, said).into_iter().filter(|t| t.sort == Sort::Named).collect();
    // What joins two dates: the word for it in English, any few words in another language.
    let by: &Regex = if pack.code() == "en" { &JOINS } else { &FEW };
    let end = |t: &Time| all.iter().any(|o| o.range.len() == t.range.len() && (joined(&lower, t, o, by) || joined(&lower, o, t, by)));
    let named = all.iter().filter(|t| t.ahead == ahead && !loose(pack, &lower, t.at) && !end(t)).map(|t| t.range);
    named.filter(|r| *r == given || (r.len() > 366 && r.holds(&given))).min_by_key(|r| r.len())
}

/// How a fact's text writes a date.
#[derive(Clone, Copy, PartialEq)]
enum Form {
    /// "In the week of 8 May 2023", "on the weekend of 13 May 2023".
    Week,
    Weekend,
    Plain,
}

static WRITTEN: Lazy<Regex> = Lazy::new(|| {
    let day = format!(r"(?:\d{{1,2}} ?(?:-|–|to|or|and) ?)?\d{{1,2}}(?: (?:{MONTH})\b,? \d{{4}})|(?:{MONTH}) \d{{1,2}},? \d{{4}}|\d{{4}}-\d{{2}}-\d{{2}}");
    re(&format!(
        r"(?P<prep>\b(?:in|on|during|over|by|for|(?:sometime )?(?:in )?(?:around|about)) )?(?:the (?P<span>week|weekend) of (?P<of>{day})\b(?P<gloss> \((?:the week|last|this|past)[^()]*\))?|(?:(?P<wd>{WEEKDAY}),? )?\b(?P<day>{day})\b|(?:(?:early|mid|late)[ -])?\b(?P<month>(?:{MONTH}) \d{{4}})\b)|\b(?P<yprep>in|during|since|over)(?: the)?(?: (?:early|mid|late|spring|summer|fall|autumn|winter)(?: of)?)*[ -](?P<year>(?:18|19|20)\d{{2}})\b"
    ))
});
/// Words after which the day a fact was said is true whatever it is about.
static BOUND: Lazy<Regex> = Lazy::new(|| re(r"\b(?:as of|before|by|until|leading up to|ending|ending on|through)(?: the week of)? ?$"));
/// "(10 May) to 14 May", and what stands before the second of them.
static OPENS: Lazy<Regex> = Lazy::new(|| re(r"^,? ?(?:to|until|till|through|and|or|-|–) ?(?:\w+,? )?(?:\d|\p{L}+ \d)"));
static CLOSES: Lazy<Regex> = Lazy::new(|| re(&format!(r"(?:\d|\b(?:{MONTH})),? ?(?:to|until|till|through|and|or|-|–) ?(?:\w+,? )?$")));
/// "Soon after", which a plan is of the day it was made, and an event told that day is not.
static SINCE: Lazy<Regex> = Lazy::new(|| re(r"(?:\b(?:soon|shortly|sometime|a while) )?\bafter ?$"));
/// Words that say a date is no exact one, before it.
static ABOUT: Lazy<Regex> = Lazy::new(|| re(r"\b(?:about|around|approximately|roughly|circa|nearly|almost|before|after)(?: the)? ?$"));
/// Words that need the date after them.
static NEEDS: Lazy<Regex> = Lazy::new(|| re(r"\b(?:is|was|are|were|be|been|to|from|until|and|or|between|due|dated|set|scheduled|planned|than|of|for|after|before)$"));

/// A fact's text with only the dates that stand: each one written in it must agree with one of
/// `known`, the times the user's words name (and whether in full, or as no exact time), or be the day the fact was
/// said where the text only bounds it ("as of", "before"). Another is taken out, and the first one taken out gives
/// its place to the user's own words with the day they were said, when there are any: 'The user got a dog ("a few weeks
/// ago", said on 27 May 2023).' `None` when the sentence cannot be told without the date.
///
/// A date that meets `refused`, the one the extractor gave and the words did not bear out, stands
/// only when it was said in full. `state` says that the fact is no event: what holds "on" the day
/// it was said holds "as of" it.
///
/// The second text is what was not read as a date, for the caller to look for one in it.
pub(crate) fn rewrite(text: &str, known: &[Known], refused: Option<Range>, quote: Option<(&str, Range, NaiveDate)>, said: NaiveDate, state: bool) -> Option<(String, String)> {
    let mut quote = quote.map(|(q, given, on)| (given, format!("(\"{}\", said on {})", q.trim().trim_matches(['"', '.', ',', ' ']), on.format("%-d %B %Y"))));
    let mut out = String::new();
    let mut unread = String::new();
    let mut from = 0;
    let mut read = 0;
    for c in WRITTEN.captures_iter(text) {
        let all = c.get(0).expect("the match");
        unread.push_str(&text[read..all.start()]);
        read = all.end();
        let form = match c.name("span").map(|s| s.as_str().to_lowercase()) {
            Some(s) if s == "week" => Form::Week,
            Some(_) => Form::Weekend,
            None => Form::Plain,
        };
        let Some(range) = written(&c) else { continue };
        let before = &text[from..all.start()];
        let lead = c.name("prep").is_some() || c.name("yprep").is_some();
        let lead_in = &text[from..c.name("prep").map_or(all.start(), |p| p.end())];
        let about = ABOUT.is_match(lead_in);
        let bounded = BOUND.is_match(lead_in) && range.holds(&Range::day(said)) || (state && range == Range::day(said) && SINCE.is_match(&text[from..all.start()]));
        let weekday_right = c.name("wd").is_none_or(|w| weekday_of(w.as_str()) == Some(range.start.weekday()));
        // All the days it writes: a weekend is named by its Saturday.
        let span = match form {
            Form::Week => Range::week(range.start),
            Form::Weekend => Range { start: range.start, end: range.start + Duration::days(1) },
            Form::Plain => range,
        };
        let doubted = refused.is_some_and(|r| r.meets(&span));
        let agrees = known.iter().filter(|k| (k.whole || !doubted) && (about || !k.loose)).any(|Known { range: k, .. }| match form {
            Form::Week => k.len() <= 7 && k.meets(&Range { start: range.start, end: range.start + Duration::days(6) }) && Range::week(range.start).meets(k),
            Form::Weekend => k.len() <= 7 && k.meets(&Range { start: range.start, end: range.start + Duration::days(1) }) && k.len() <= 2,
            Form::Plain => {
                // One end of a run of days written as two dates.
                range.holds(k) || (range.len() == 1 && ((range.start == k.start && OPENS.is_match(&text[all.end()..])) || (range.start == k.end && CLOSES.is_match(before))))
            }
        });
        if bounded || (agrees && weekday_right) {
            continue;
        }
        if let (true, Some(w), Some(day)) = (agrees, c.name("wd"), c.name("day")) {
            // The right day under the name of another weekday: the name goes.
            out.push_str(&text[from..w.start()]);
            from = day.start();
            continue;
        }
        let after = &text[all.end()..];
        // "Was planning a trip on 27 May": what holds is true as of the day it was said.
        if quote.is_none() && state && range == Range::day(said) && c.name("prep").is_some_and(|p| p.as_str().eq_ignore_ascii_case("on ")) {
            out.push_str(before);
            out.push_str(if from == 0 && before.is_empty() { "As of " } else { "as of " });
            out.push_str(&said.format("%-d %B %Y").to_string());
            from = all.end();
            continue;
        }
        match quote.take_if(|(given, _)| given.meets(&span)) {
            Some((_, q)) => {
                out.push_str(before.strip_suffix("as of ").unwrap_or(before));
                out.push_str(&q);
                from = all.end();
            }
            None => {
                // An event told on a day did not happen after it: "after" goes with the day.
                let since = SINCE.find(before).filter(|_| range == Range::day(said));
                let trimmed = since.map_or(before, |m| &before[..m.start()]).trim_end();
                let ends = after.is_empty() || !after.starts_with(' ');
                if !(lead || since.is_some() || trimmed.ends_with(',')) || before.ends_with('(') || (NEEDS.is_match(trimmed) && ends) {
                    return None;
                }
                // Between two commas both go; before one, it stays.
                let both = trimmed.ends_with(',') && after.starts_with(',');
                let first = out.is_empty() && trimmed.is_empty();
                out.push_str(if both || (trimmed.ends_with(',') && ends) { trimmed.trim_end_matches(',') } else { trimmed });
                from = all.end() + usize::from(both || (first && after.starts_with(',')));
            }
        }
    }
    out.push_str(&text[from..]);
    let out = out.trim();
    if !out.chars().any(char::is_alphanumeric) {
        return None;
    }
    let mut chars = out.chars();
    unread.push_str(&text[read..]);
    chars.next().map(|c| (c.to_uppercase().chain(chars).collect(), unread))
}

/// Whether a fact's text writes a date.
pub(crate) fn dated(text: &str) -> bool {
    WRITTEN.is_match(text)
}

/// The days a date written in a fact covers.
fn written(c: &regex::Captures) -> Option<Range> {
    let text = ["of", "day", "month", "year"].iter().find_map(|n| c.name(n))?.as_str();
    if let Some(r) = Range::parse(text) {
        return Some(r);
    }
    let words: Vec<&str> = text.split([' ', ',', '-', '–']).filter(|w| !w.is_empty()).collect();
    let year = words.last()?.parse().ok()?;
    let month = words.iter().find_map(|w| month_number(w).filter(|_| w.chars().all(char::is_alphabetic)))?;
    let days: Vec<NaiveDate> = words[..words.len() - 1].iter().filter_map(|w| w.parse().ok()).filter_map(|d| NaiveDate::from_ymd_opt(year, month, d)).collect();
    match (days.as_slice(), words.len()) {
        ([], 2) => NaiveDate::from_ymd_opt(year, month, 1).and_then(Range::month),
        ([d], 3) => Some(Range::day(*d)),
        ([a, b], _) if a <= b => Some(Range { start: *a, end: *b }),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn range(s: &str) -> Range {
        let mut ends = s.split('/').map(|p| Range::parse(p).unwrap());
        let first = ends.next().unwrap();
        Range { start: first.start, end: ends.next().map_or(first.end, |r| r.end) }
    }

    /// The words decide, and a date they do not name is none. Said on Friday 26 May 2023.
    #[test]
    fn a_quotation_is_worked_out_by_the_rules() {
        let en = crate::lang::Languages::english();
        let said: DateTime<Utc> = "2023-05-26T10:00:00Z".parse().unwrap();
        let get = |quote: &str, given: &str, ahead: bool| resolve(en.default_pack(), quote, range(given), said, ahead).map(|r| r.stamp()).unwrap_or_default();
        for (quote, given, want) in [
            ("yesterday", "2023-05-25", "2023-05-25"),
            ("last night", "2023-05-25", "2023-05-25"),
            ("the day before yesterday", "2023-05-24", "2023-05-24"),
            ("on Saturday", "2023-05-20", "2023-05-20"),
            ("two Sundays ago", "2023-05-07", "2023-05-14"),
            ("two weekends ago", "2023-05-15", "2023-05-13/2023-05-14"),
            ("three weeks ago", "2023-05-01", "2023-05-01/2023-05-07"),
            ("Tuesday last week", "2023-05-23", "2023-05-16"),
            ("last month, on the 15th", "2023-04-15", "2023-04-15"),
            ("earlier in February, on the 8th", "2023-02-08", "2023-02-08"),
            ("on the 3rd of March", "2023-03-03", "2023-03-03"),
            ("April 17th", "2023-04-17", "2023-04-17"),
            ("in November", "2022-11", "2022-11"),
            ("on Valentine's Day", "2023-02-14", "2023-02-14"),
            ("4/26/74", "1974-04-26", "1974-04-26"),
            ("10/2021", "2021-10", "2021-10"),
            ("the last week of April", "2023-04-24", "2023-04"),
            ("in the 1920s", "1920", "1920-01-01/1929-12-31"),
            // No exact time, or one the rules do not read.
            ("a few weeks ago", "2023-05-01", ""),
            ("a couple of weeks ago", "2023-05-08", ""),
            ("about a month ago", "2023-04", ""),
            ("last summer", "2022", ""),
            ("the week before last weekend", "2023-05-08", ""),
            ("a week from Friday", "2023-06-02", ""),
            ("on Black Friday", "2022-11-25", "2022-11-25"),
            ("during the Black Friday sales", "2022-11", "2022-11"),
            ("for the past month", "2023-05-26", ""),
            ("on a Saturday", "2023-05-20", ""),
            ("just", "2023-05-26", ""),
            // Two dates are the ends of a time, and neither is it.
            ("3 March and 5 March", "2023-03-03", ""),
            ("from 3 March to 5 March", "2023-03-03", "2023-03-03/2023-03-05"),
            ("Jan 2015 - May 2017", "2015-01", "2015-01-01/2017-05-31"),
            ("ordered it on January 25th and it came on January 30th", "2023-01-25", "2023-01-25"),
            // The extractor's day is of another month: which one is not certain.
            ("on the 10th", "2023-04-10", ""),
            ("on Friday", "2023-05-26", ""),
        ] {
            assert_eq!(get(quote, given, false), want, "{quote}");
        }
        for (quote, given, want) in [
            ("tomorrow", "2023-05-27", "2023-05-27"),
            ("next Friday", "2023-06-09", "2023-06-09"),
            ("this weekend", "2023-05-27", "2023-05-27/2023-05-28"),
            ("within two days", "2023-05-27", "2023-05-26/2023-05-28"),
            ("in two days", "2023-05-28", "2023-05-28"),
            ("in two weeks", "2023-06-05", "2023-06-05/2023-06-11"),
            ("next month", "2023-06", "2023-06"),
            ("in June", "2023-06", "2023-06"),
            ("yesterday", "2023-05-25", ""),
            // Named by its Monday, although that day is over.
            ("this week", "2023-05-22", "2023-05-26/2023-05-28"),
            ("upcoming week", "2023-05-29", "2023-05-29/2023-06-04"),
        ] {
            assert_eq!(get(quote, given, true), want, "{quote}");
        }
        let past = |quote: &str, given: &str| only_past(en.default_pack(), quote, range(given), said);
        assert_eq!((past("last month", "2023-04-12"), past("May 6th, 2023", "2023-05-06")), (Some(range("2023-04")), Some(range("2023-05-06"))));
        assert_eq!((past("on Thursday", "2023-05-25"), past("last month", "2023-03")), (None, None));
        // The packs carry the same rules: counts, vague counts and months.
        let de = crate::lang::Languages::load(&crate::config::LanguageConfig { enabled: vec!["de".into()], default: "de".into(), packs_dir: String::new() }).unwrap();
        let get = |quote: &str, given: &str| resolve(de.default_pack(), quote, range(given), said, false).map(|r| r.stamp()).unwrap_or_default();
        assert_eq!((get("gestern", "2023-05-25"), get("vor zwei Wochen", "2023-05-08")), ("2023-05-25".into(), "2023-05-08/2023-05-14".into()));
        // A word beside the time that is not known to leave it as it is: not exact.
        assert_eq!((get("am 3. Mai", "2023-05-03"), get("ungefähr vor zwei Wochen", "2023-05-08")), ("2023-05-03".into(), String::new()));
        assert!(tells_when(de.default_pack(), "vor ein paar Wochen") && !tells_when(de.default_pack(), "einen Hund"));
        assert_eq!((get("vor ein paar Wochen", "2023-05-01"), get("im letzten Sommer", "2022")), (String::new(), String::new()));
    }

    /// Every pack reads its own phrases with the small words that go with them, and takes no
    /// date that was said as about or before a day. Said on Friday 26 May 2023.
    #[test]
    fn a_date_is_read_with_the_words_beside_it() {
        let said: DateTime<Utc> = "2023-05-26T10:00:00Z".parse().unwrap();
        let cases = [
            ("cs", "za poslední měsíc", "2023-05-10", true),
            ("es", "durante el mes pasado", "2023-04", true),
            ("fr", "l'année dernière", "2022", true),
            ("fr", "au mois de mars", "2023-03", true),
            ("it", "la settimana scorsa", "2023-05-15", true),
            ("mt", "ix-xahar li għadda", "2023-04", true),
            ("mt", "is-sena li għaddiet", "2022", true),
            ("pt", "no dia 3 de março", "2023-03-03", true),
            ("pl", "w dniu 3 marca", "2023-03-03", true),
            ("nl", "het afgelopen jaar", "2023-01", true),
            ("nl", "het afgelopen weekend", "2023-05-20", true),
            ("de", "im Jahr 2021", "2021", true),
            ("fr", "du 3 mars au 5 mars en 2023", "2023-03-03", false),
            ("de", "vom 3. März bis 5. März", "2023-03-03", false),
            ("de", "etwa am 3. März", "2023-03-03", false),
            ("fr", "vers le 3 mars", "2023-03-03", false),
            ("hu", "március 3 előtt", "2023-03-03", false),
            ("fr", "3 mars 2021", "2021-03-03", true),
            ("fr", "3 mars   2021", "2021-03-03", true),
            ("fr", "3 mars   2021 environ", "2021-03-03", false),
            ("es", "el 3 de marzo de 2021", "2021-03-03", true),
            ("es", "el 3 de marzo  de  2021", "2021-03-03", true),
            ("fr", "3 mars environ", "2023-03-03", false),
            ("fr", "3 mars 2021 environ", "2021-03-03", false),
            ("fr", "3 mars 2021 environ, je crois", "2021-03-03", false),
            ("fr", "après le 3 mars", "2023-03-03", false),
            ("de", "nach dem 3. März", "2023-03-03", false),
            ("pl", "po 3 marca", "2023-03-03", false),
            // Typed without its accents.
            ("ro", "dupa 2021", "2021", false),
            ("ro", "înainte de 2021", "2021", false),
            ("ro", "inainte de 2021", "2021", false),
            ("cs", "pred 3. březnem", "2023-03-03", false),
        ];
        for (code, quote, given, stands) in cases {
            let langs = crate::lang::Languages::load(&crate::config::LanguageConfig { enabled: vec![code.into()], default: code.into(), packs_dir: String::new() }).unwrap();
            let pack = langs.default_pack();
            let got = resolve(pack, quote, range(given), said, false);
            assert_eq!(got.is_some(), stands, "{code}: {quote}: {got:?}");
            if !stands {
                assert_eq!(stated(pack, quote, range(given), said, false), None, "{code}: {quote}");
            }
        }
        // A word after the date may be of what follows it: where to, or what time of the day.
        for (code, text) in [("fr", "Je suis parti le 3 mars après le déjeuner"), ("de", "Ich bin am 3. März nach Berlin gezogen"), ("pl", "To było 3 marca po południu")] {
            let langs = crate::lang::Languages::load(&crate::config::LanguageConfig { enabled: vec![code.into()], default: code.into(), packs_dir: String::new() }).unwrap();
            assert!(stated(langs.default_pack(), text, range("2023-03-03"), said, false).is_some(), "{code}");
            assert!(named_in(langs.default_pack(), text, said, false).iter().all(|k| !k.loose), "{code}");
        }
        let en = crate::lang::Languages::english();
        let by_name = |text: &str| stated(en.default_pack(), text, range("2023-05-03"), said, false).is_some();
        assert!(by_name("I got a dog on 3 May 2023 before lunch") && by_name("It was 3 May, about a dog"));
        for not in ["I got it around 3 May 2023", "shortly before the 3rd of May", "3 May or so", "from 3 May 2023 to 5 May 2023"] {
            assert!(!by_name(not), "{not}");
        }
    }

    /// In a text, only the dates among the known ones stay. Said on 27 May 2023.
    #[test]
    fn a_text_keeps_only_dates_that_stand() {
        let said = NaiveDate::from_ymd_opt(2023, 5, 27).unwrap();
        let run = |text: &str, known: &[&str], state: bool| {
            rewrite(text, &known.iter().map(|k| Known { range: range(k), whole: false, loose: false }).collect::<Vec<_>>(), None, None, said, state).map(|(t, _)| t)
        };
        for (text, want) in [
            ("On 20 May 2023, the user asked for a loan.", Some("The user asked for a loan.")),
            ("The user, on May 20, 2023, sold a desk.", Some("The user sold a desk.")),
            ("The user sold a desk on Saturday, 20 May 2023, and a lamp.", Some("The user sold a desk, and a lamp.")),
            ("The user got a dog in the week of 15 May 2023 (last week).", Some("The user got a dog.")),
            ("The user got a dog on the weekend of 20 May 2023 in Tartu.", Some("The user got a dog in Tartu.")),
            ("The user got a dog in summer 2021.", Some("The user got a dog.")),
            ("The user got a pet (a dog on 20 May 2023).", Some("The user got a pet (a dog).")),
            // True whatever it is about.
            ("The user bakes a lot, as of 27 May 2023.", Some("The user bakes a lot, as of 27 May 2023.")),
            ("The user got a dog shortly before 27 May 2023.", Some("The user got a dog shortly before 27 May 2023.")),
            // The sentence needs it.
            ("The wedding is on 27 May 2023.", None),
            ("The user has a ticket of 20 May 2023.", None),
            ("The user got a dog before 20 May 2023.", None),
            // Told on that day, it was not after it.
            ("The user got a dog soon after 27 May 2023.", Some("The user got a dog.")),
        ] {
            assert_eq!(run(text, &[], false).as_deref(), want, "{text}");
        }
        let plan = "The user plans to get a dog soon after 27 May 2023.";
        assert_eq!(run(plan, &[], true).unwrap(), plan);
        assert_eq!(run("The user is tired on 27 May 2023.", &[], true).unwrap(), "The user is tired as of 27 May 2023.");
        // As precise as the words, or less; the week of a day in it; the wrong weekday goes.
        assert_eq!(run("A dog on 12 April 2023.", &["2023-04"], false).unwrap(), "A dog.");
        // The first day of a month is a day too; the ends of a run of days are its own.
        assert_eq!(run("A bike, 1 April 2023, was bought.", &["2023-04"], false).unwrap(), "A bike was bought.");
        assert_eq!(run("Rome from 12 to 16 May 2023.", &["2023-05-10/2023-05-14"], false), None);
        for ends in ["Rome from 10 May 2023 to 14 May 2023.", "Rome from 10 May to 14 May 2023.", "Rome between May 10 and May 14, 2023."] {
            assert_eq!(run(ends, &["2023-05-10/2023-05-14"], false).unwrap(), ends);
        }
        for (text, known) in
            [("A dog in April 2023.", "2023-04-12"), ("A dog in the week of 15 May 2023.", "2023-05-15/2023-05-21"), ("Rome from 10 to 14 May 2023.", "2023-05-10/2023-05-14")]
        {
            assert_eq!(run(text, &[known], false).unwrap(), text);
        }
        assert_eq!(run("A dog on Saturday, 12 March 2023.", &["2023-03-12"], false).unwrap(), "A dog on 12 March 2023.");
    }
}
