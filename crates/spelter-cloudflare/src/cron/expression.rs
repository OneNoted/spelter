use std::borrow::Cow;
use std::fmt;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use spelter::{Error, Result};

const MINUTE: i64 = 60_000;
const DAY: i64 = 24 * 60 * MINUTE;

const MONTHS: &[&str] = &[
    "JAN", "FEB", "MAR", "APR", "MAY", "JUN", "JUL", "AUG", "SEP", "OCT", "NOV", "DEC",
];
const WEEKDAYS: &[&str] = &["SUN", "MON", "TUE", "WED", "THU", "FRI", "SAT"];

/// A schedule in UTC: minute, hour, day of the month, month and weekday. The
/// compiler reads what [`cron!`](crate::cron!) is given:
///
/// ```
/// use spelter_cloudflare::cron;
///
/// let three: cron::Cron = cron!("0 3 * * *");
/// let nine: cron::ZonedCron = cron!("0 9 * * MON-FRI", "Europe/Stockholm");
/// # fn of(user: (&str, &str)) -> spelter::Result<cron::ZonedCron> {
/// let theirs = cron::Cron::parse(user.0)?.zone(user.1);
/// # Ok(theirs)
/// # }
/// ```
///
/// | field | values | alone |
/// |---|---|---|
/// | minute | `0` to `59` | |
/// | hour | `0` to `23` | |
/// | day of the month | `1` to `31` | `L` the last, `L-3` three before it, `15W` the weekday nearest to the 15th, `LW` the last weekday |
/// | month | `1` to `12`, `JAN` to `DEC` | |
/// | weekday | `SUN` to `SAT` | `FRIL` the last Friday, `FRI#2` the second |
///
/// Each field is `*`, a value, a range `1-5`, a list `1,15`, or any of them with
/// a step, `*/10`. A range over the end is two:
/// `22-23,0-2`. **A weekday is
/// written by its name**, since a number means one day in a Worker's
/// [cron trigger](https://developers.cloudflare.com/workers/configuration/cron-triggers/#supported-cron-expressions)
/// and another almost everywhere else.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Cron(Cow<'static, str>);

/// A [`Cron`] in a [time zone](https://www.iana.org/time-zones), for a job of a
/// Durable Object.
///
/// When the clocks go forward, a time they skip runs an hour later by the clock.
/// When they go back, a time that comes twice runs once, the first time. One with
/// `*` for the hour runs in every hour that passes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ZonedCron {
    cron: Cron,
    zone: Option<Cow<'static, str>>,
}

impl From<Cron> for ZonedCron {
    fn from(cron: Cron) -> Self {
        ZonedCron { cron, zone: None }
    }
}

impl fmt::Display for ZonedCron {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let zone = self.zone.as_deref().unwrap_or("UTC");
        write!(f, "{} in {zone}", self.cron.0)
    }
}

/// What a Worker's cron trigger takes.
#[diagnostic::on_unimplemented(
    message = "a Worker's cron trigger takes `cron!(\"0 3 * * *\")`, and runs in UTC",
    label = "this is not a `Cron`",
    note = "a job of a Durable Object can follow a time zone"
)]
pub trait InUtc {
    #[doc(hidden)]
    fn text(self) -> String;
}

impl InUtc for Cron {
    fn text(self) -> String {
        self.0.into_owned()
    }
}

impl Cron {
    #[doc(hidden)]
    pub const fn __checked(text: &'static str) -> Self {
        match Times::read(text) {
            Ok(_) => {}
            Err(Why::Says(why)) => panic!("{}", why),
            Err(Why::OverTheEnd(range, dash, length, step, ends)) => {
                let why = as_two(range.split_at(length).0, dash, step, ends);
                panic!("{}", why.as_str())
            }
        }
        Cron(Cow::Borrowed(text))
    }

    #[doc(hidden)]
    pub const fn __in(self, zone: &'static str) -> ZonedCron {
        ZonedCron {
            cron: self,
            zone: Some(Cow::Borrowed(zone)),
        }
    }

    /// Read an expression that is known only while the program runs.
    pub fn parse(text: impl Into<String>) -> Result<Self> {
        let cron = Cron(Cow::Owned(text.into()));
        cron.times().map(|_| cron)
    }

    /// In a time zone that is known only while the program runs. One that does not
    /// exist is an error when the job is scheduled.
    pub fn zone(self, name: impl Into<String>) -> ZonedCron {
        ZonedCron::stored(self.text(), Some(name.into()))
    }

    fn times(&self) -> Result<Times> {
        Times::read(&self.0).map_err(|why| {
            let why = match why {
                Why::Says(why) => why.to_owned(),
                Why::OverTheEnd(range, dash, length, step, ends) => {
                    let why = as_two(&range[..length], dash, step, ends);
                    why.as_str().to_owned()
                }
            };
            Error::invalid(format!("the cron expression {:?}: {why}", self.0))
        })
    }
}

impl ZonedCron {
    /// When it is due first after `time`.
    pub fn next(&self, time: SystemTime) -> Result<SystemTime> {
        let time = time.duration_since(UNIX_EPOCH).unwrap_or_default();
        let next = self.after(time.as_millis() as i64)?;
        Ok(UNIX_EPOCH + Duration::from_millis(next as u64))
    }

    pub(crate) fn stored(text: String, zone: Option<String>) -> Self {
        ZonedCron {
            cron: Cron(text.into()),
            zone: zone.map(Cow::from),
        }
    }

    pub(crate) fn into_parts(self) -> (String, Option<String>) {
        (self.cron.text(), self.zone.map(Cow::into_owned))
    }

    pub(crate) fn after(&self, time: i64) -> Result<i64> {
        let times = self.cron.times()?;
        let zone = self.zone.as_deref().map(Zone::of).transpose()?;
        let offset = |at: i64| zone.as_ref().map_or(Ok(0), |zone| zone.offset(at));
        let today = (time + offset(time)?).div_euclid(DAY);
        // A 29 February on the same weekday can be forty years away.
        // https://en.wikipedia.org/wiki/Leap_year#Gregorian_calendar
        for day in (today - 1..today + 41 * 366).filter(|day| times.day(*day)) {
            let around = (offset(day * DAY - DAY)?, offset(day * DAY + 2 * DAY)?);
            let mut first: Option<i64> = None;
            for clock in times.minutes().map(|minute| day * DAY + minute * MINUTE) {
                let (before, after) = (clock - around.0, clock - around.1);
                if first.is_some_and(|first| before.min(after) >= first) {
                    break;
                }
                if before.max(after) <= time {
                    continue;
                }
                let there = [
                    offset(before)? == around.0,
                    before != after && offset(after)? == around.1,
                ];
                let mut found = match there {
                    [true, true] if times.every_hour => vec![before, after],
                    [true, true] => vec![before.min(after)],
                    [true, false] => vec![before],
                    [false, true] => vec![after],
                    [false, false] if times.every_hour => Vec::new(),
                    [false, false] => vec![before],
                };
                found.extend(first);
                first = found.into_iter().filter(|at| *at > time).min();
            }
            if let Some(first) = first {
                return Ok(first);
            }
        }
        Err(Error::invalid(format!("{self} never comes")))
    }
}

/// Which values of each field are meant, by bit.
struct Times {
    minutes: u64,
    hours: u64,
    days: u64,
    months: u64,
    weekdays: u64,
    every_hour: bool,
    alone: Option<Alone>,
}

/// A day that takes the whole field.
#[derive(Clone, Copy)]
enum Alone {
    /// This many before the last one of the month, or the weekday nearest to it.
    Last(u64, bool),
    Nearest(u64),
    LastOf(u64),
    NthOf(u64, u64),
}

const fn blank(letter: u8) -> bool {
    letter == b' ' || letter == b'\t'
}

impl Times {
    const fn read(text: &str) -> std::result::Result<Self, Why> {
        let text = text.as_bytes();
        let (mut fields, mut all, mut alone) = ([0; 5], [false; 5], None);
        let (mut at, mut count) = (0, 0);
        while at < text.len() {
            let from = at;
            while at < text.len() && !blank(text[at]) {
                at += 1;
            }
            let one = text.split_at(at).0.split_at(from).1;
            if count < 5 && !one.is_empty() {
                all[count] = one.len() == 1 && one[0] == b'*';
                (fields[count], alone) = match (day_alone(one, count), alone) {
                    (Some((bits, day)), _) => (bits, Some(day)),
                    (None, alone) => match field(one, &FIELDS[count]) {
                        Ok(bits) => (bits, alone),
                        Err(why) => return Err(why),
                    },
                };
            }
            count += 1;
            let end = at;
            while at < text.len() && blank(text[at]) {
                at += 1;
            }
            if one.is_empty() || (at == text.len() && at > end) {
                count = 0;
                break;
            }
        }
        let [minutes, hours, days, months, weekdays] = fields;
        if count != 5 {
            return Err(Why::Says(
                "it is five fields with spaces between them: minute, hour, day of the month, month and weekday",
            ));
        }
        if !all[2] && !all[4] {
            return Err(Why::Says(
                "it names a day of the month and a weekday, which some read as both and some as either: use two of them",
            ));
        }
        let long = [31, 29, 31, 30, 31, 30, 31, 31, 30, 31, 30, 31];
        let mut month = 0;
        while months >> (month + 1) & 1 == 0 || days & ((2 << long[month]) - 1) == 0 {
            month += 1;
            if month == 12 {
                return Err(Why::Says(
                    "it never comes, since none of its months has that day",
                ));
            }
        }
        if let Some(Alone::Nearest(day)) = alone {
            let mut month = 0;
            while month < 12 {
                let always = if month == 1 { 28 } else { long[month] };
                if months >> (month + 1) & 1 == 1 && day > always {
                    return Err(Why::Says(match day {
                        29 => {
                            "some of its months can lack a day 29: write LW for the last weekday, or name the months"
                        }
                        30 => {
                            "some of its months have no day 30: write LW for the last weekday, or name the months"
                        }
                        _ => {
                            "some of its months have no day 31: write LW for the last weekday, or name the months"
                        }
                    }));
                }
                month += 1;
            }
        }
        Ok(Times {
            minutes,
            hours,
            days,
            months,
            weekdays,
            every_hour: all[1],
            alone,
        })
    }

    fn day(&self, days: i64) -> bool {
        let (_, month, day) = civil(days);
        let weekday = (days + 4).rem_euclid(7);
        if self.months >> month & 1 == 0 {
            return false;
        }
        let Some(alone) = self.alone else {
            return self.days >> day & 1 == 1 && self.weekdays >> weekday & 1 == 1;
        };
        let last = (28..=31).rfind(|last| civil(days + last - day).1 == month);
        let last = last.unwrap_or_default();
        let nearest = |target: i64| {
            let shift = match (weekday + target - day).rem_euclid(7) {
                0 if target == last => -2,
                0 => 1,
                6 if target == 1 => 2,
                6 => -1,
                _ => 0,
            };
            day == target + shift
        };
        match alone {
            Alone::Last(before, false) => day == last - before as i64,
            Alone::Last(before, true) => nearest(last - before as i64),
            Alone::Nearest(target) => nearest(target as i64),
            Alone::LastOf(this) => weekday == this as i64 && day + 7 > last,
            Alone::NthOf(this, nth) => weekday == this as i64 && (day - 1) / 7 + 1 == nth as i64,
        }
    }

    fn minutes(&self) -> impl Iterator<Item = i64> {
        let each = |bits: u64, up_to: i64| (0..up_to).filter(move |bit| bits >> bit & 1 == 1);
        let minutes = self.minutes;
        each(self.hours, 24)
            .flat_map(move |hour| each(minutes, 60).map(move |minute| hour * 60 + minute))
    }
}

/// The least, the most, how both are written, all names, and what to say of
/// anything else.
struct Field(
    u64,
    u64,
    [&'static str; 2],
    &'static [&'static str],
    &'static str,
);

const FIELDS: [Field; 5] = [
    Field(0, 59, ["0", "59"], &[], "a minute is 0 to 59"),
    Field(0, 23, ["0", "23"], &[], "an hour is 0 to 23"),
    Field(
        1,
        31,
        ["1", "31"],
        &[],
        "a day of the month is 1 to 31, or alone L, L-3, LW or 15W",
    ),
    Field(
        1,
        12,
        ["JAN", "DEC"],
        MONTHS,
        "a month is 1 to 12, or JAN to DEC",
    ),
    Field(
        0,
        6,
        ["SUN", "SAT"],
        WEEKDAYS,
        "a weekday is a name, SUN to SAT, or alone FRIL or FRI#1 to FRI#5: 1 is Sunday in a Worker's cron trigger and Monday elsewhere",
    ),
];

/// Why a text is no expression.
enum Why {
    Says(&'static str),
    /// A range such as `22-2`: its text, where the dash is, how long it is, and
    /// whether a step follows.
    OverTheEnd([u8; 8], usize, usize, bool, [&'static str; 2]),
}

/// Text that the compiler puts together.
struct Text([u8; 80], usize);

impl Text {
    const fn and(mut self, more: &[u8]) -> Self {
        let mut at = 0;
        while at < more.len() {
            self.0[self.1] = more[at];
            self.1 += 1;
            at += 1;
        }
        self
    }

    const fn as_str(&self) -> &str {
        match str::from_utf8(self.0.split_at(self.1).0) {
            Ok(text) => text,
            Err(_) => "",
        }
    }
}

/// `22-2` as `22-23,0-2`.
const fn as_two(range: &[u8], dash: usize, step: bool, ends: [&'static str; 2]) -> Text {
    let (from, to) = (range.split_at(dash).0, range.split_at(dash + 1).1);
    let (least, most) = (ends[0].as_bytes(), ends[1].as_bytes());
    let text = Text([0; 80], 0).and(b"Cloudflare runs ").and(range);
    let mut text = text.and(b" too early: write ");
    if step {
        return text.and(b"its values as a list");
    }
    text = text.and(from);
    if !from.eq_ignore_ascii_case(most) {
        text = text.and(b"-").and(most);
    }
    text = text.and(b",");
    if !to.eq_ignore_ascii_case(least) {
        text = text.and(least).and(b"-");
    }
    text.and(to)
}

const fn follows(text: &[u8], at: &mut usize, letter: u8) -> bool {
    let follows = *at < text.len() && text[*at] == letter;
    *at += follows as usize;
    follows
}

const fn number(text: &[u8], at: &mut usize) -> Option<u64> {
    let (from, mut number) = (*at, 0);
    while *at < text.len() && text[*at].is_ascii_digit() && *at < from + 3 {
        number = number * 10 + (text[*at] - b'0') as u64;
        *at += 1;
    }
    if *at > from { Some(number) } else { None }
}

const fn value(text: &[u8], at: &mut usize, field: &Field) -> Option<u64> {
    let Field(least, most, _, names, _) = *field;
    let (rest, mut name) = (text.split_at(*at).1, 0);
    while name < names.len() {
        let known = names[name].as_bytes();
        if rest.len() >= 3 && rest.split_at(3).0.eq_ignore_ascii_case(known) {
            *at += 3;
            return Some(name as u64 + least);
        }
        name += 1;
    }
    match number(text, at) {
        Some(number) if most != 6 && least <= number && number <= most => Some(number),
        _ => None,
    }
}

/// A day that takes the whole field, and the days a month needs to have for it.
const fn day_alone(text: &[u8], field: usize) -> Option<(u64, Alone)> {
    let mut at = 0;
    let read = if field == 2 && follows(text, &mut at, b'L') {
        let before = match follows(text, &mut at, b'-') {
            true => number(text, &mut at),
            false => Some(0),
        };
        match before {
            Some(before) if at == 1 || (0 < before && before <= 30) => {
                let near = at == 1 && follows(text, &mut at, b'W');
                (2 << before, Alone::Last(before, near))
            }
            _ => return None,
        }
    } else if field == 2 {
        match value(text, &mut at, &FIELDS[2]) {
            Some(day) if follows(text, &mut at, b'W') => (1 << day, Alone::Nearest(day)),
            _ => return None,
        }
    } else if field == 4 {
        let Some(day) = value(text, &mut at, &FIELDS[4]) else {
            return None;
        };
        if follows(text, &mut at, b'L') {
            (1 << day, Alone::LastOf(day))
        } else if follows(text, &mut at, b'#') {
            match number(text, &mut at) {
                Some(nth) if 0 < nth && nth <= 5 => (1 << day, Alone::NthOf(day, nth)),
                _ => return None,
            }
        } else {
            return None;
        }
    } else {
        return None;
    };
    if at == text.len() { Some(read) } else { None }
}

const fn field(text: &[u8], field: &Field) -> std::result::Result<u64, Why> {
    let Field(least, most, ends, _, takes) = *field;
    let (mut bits, mut at) = (0, 0);
    loop {
        let (mut from, mut to, begins) = (least, most, at);
        let all = at == 0 && follows(text, &mut at, b'*');
        if !all {
            let Some(first) = value(text, &mut at, field) else {
                return Err(Why::Says(takes));
            };
            (from, to) = (first, first);
            let dash = at;
            if follows(text, &mut at, b'-') {
                let Some(last) = value(text, &mut at, field) else {
                    return Err(Why::Says(takes));
                };
                to = last;
                if from > to {
                    let (mut range, mut copied) = ([0; 8], 0);
                    while copied < at - begins {
                        range[copied] = text[begins + copied];
                        copied += 1;
                    }
                    let step = at < text.len() && text[at] == b'/';
                    return Err(Why::OverTheEnd(range, dash - begins, copied, step, ends));
                }
            } else if at < text.len() && text[at] == b'/' {
                to = most;
            }
        }
        let mut step = 1;
        if follows(text, &mut at, b'/') {
            step = match number(text, &mut at) {
                Some(step) if 0 < step && step <= most - least => step,
                _ => return Err(Why::Says("a step is above 0 and shorter than its field")),
            };
        } else if all && at < text.len() {
            return Err(Why::Says(takes));
        }
        while from <= to {
            bits |= 1 << from;
            from += step;
        }
        if at == text.len() {
            return Ok(bits);
        }
        if !follows(text, &mut at, b',') {
            return Err(Why::Says(takes));
        }
    }
}

/// Year, month and day of a day since 1970.
// https://howardhinnant.github.io/date_algorithms.html#civil_from_days
pub(crate) fn civil(days: i64) -> (i64, i64, i64) {
    let days = days + 719_468;
    let (era, day) = (days.div_euclid(146_097), days.rem_euclid(146_097));
    let year = (day - day / 1460 + day / 36_524 - day / 146_096) / 365;
    let day = day - (365 * year + year / 4 - year / 100);
    let shifted = (5 * day + 2) / 153;
    let month = if shifted < 10 {
        shifted + 3
    } else {
        shifted - 9
    };
    let year = year + era * 400 + i64::from(month <= 2);
    (year, month, day - (153 * shifted + 2) / 5 + 1)
}

fn unknown(zone: &str) -> Error {
    Error::invalid(format!(
        "there is no time zone {zone:?}: write one such as Europe/Stockholm"
    ))
}

#[cfg(target_arch = "wasm32")]
use intl::Zone;

#[cfg(target_arch = "wasm32")]
mod intl {
    use ::worker::js_sys::{Array, Function, Object, Reflect, global};
    use wasm_bindgen::{JsCast, JsValue};

    use super::{DAY, MINUTE, Result, unknown};

    /// The runtime knows the time zones, so that the program carries none.
    pub(super) struct Zone(Function);

    impl Zone {
        pub(super) fn of(name: &str) -> Result<Self> {
            let made = || {
                let options = Object::new();
                let numbers = ["year", "month", "day", "hour", "minute", "second"];
                let all = numbers.map(|part| (part, "numeric"));
                for (option, value) in [("timeZone", name), ("hourCycle", "h23")]
                    .into_iter()
                    .chain(all)
                {
                    Reflect::set(&options, &option.into(), &value.into())?;
                }
                let intl = Reflect::get(&global(), &"Intl".into())?;
                let format = Reflect::get(&intl, &"DateTimeFormat".into())?;
                let arguments = Array::of2(&"en-US".into(), &options);
                let format =
                    Reflect::construct::<fn() -> JsValue>(format.unchecked_ref(), &arguments)?;
                Reflect::get(&format, &"format".into())
            };
            let made: std::result::Result<JsValue, JsValue> = made();
            Ok(Zone(made.map_err(|_| unknown(name))?.unchecked_into()))
        }

        pub(super) fn offset(&self, at: i64) -> Result<i64> {
            let said = self.0.call1(&JsValue::UNDEFINED, &(at as f64).into());
            let said = said
                .ok()
                .and_then(|said| said.as_string())
                .unwrap_or_default();
            let numbers: Vec<i64> = said
                .split(|letter: char| !letter.is_ascii_digit())
                .filter_map(|number| number.parse().ok())
                .collect();
            let [month, day, year, hour, minute, second] = numbers[..] else {
                return Err(spelter::Error::msg(format!(
                    "the runtime tells the time as {said:?}"
                )));
            };
            let clock = hour * 60 * MINUTE + minute * MINUTE + second * 1000;
            Ok(days(year, month, day) * DAY + clock - at.div_euclid(1000) * 1000)
        }
    }

    // https://howardhinnant.github.io/date_algorithms.html#days_from_civil
    fn days(year: i64, month: i64, day: i64) -> i64 {
        let year = year - i64::from(month <= 2);
        let (era, of_era) = (year.div_euclid(400), year.rem_euclid(400));
        let shifted = if month > 2 { month - 3 } else { month + 9 };
        let of_year = (153 * shifted + 2) / 5 + day - 1;
        era * 146_097 + of_era * 365 + of_era / 4 - of_era / 100 + of_year - 719_468
    }
}

#[cfg(all(not(target_arch = "wasm32"), not(spelter_function)))]
struct Zone(jiff::tz::TimeZone);

#[cfg(all(not(target_arch = "wasm32"), not(spelter_function)))]
impl Zone {
    fn of(name: &str) -> Result<Self> {
        jiff::tz::TimeZone::get(name)
            .map(Zone)
            .map_err(|_| unknown(name))
    }

    fn offset(&self, at: i64) -> Result<i64> {
        let at = jiff::Timestamp::from_millisecond(at);
        let at = at.map_err(|error| Error::invalid(error.to_string()))?;
        Ok(i64::from(self.0.to_offset(at).seconds()) * 1000)
    }
}

#[cfg(all(not(target_arch = "wasm32"), spelter_function))]
struct Zone;

#[cfg(all(not(target_arch = "wasm32"), spelter_function))]
impl Zone {
    fn of(name: &str) -> Result<Self> {
        Err(unknown(name))
    }

    fn offset(&self, _: i64) -> Result<i64> {
        Ok(0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(text: &str) -> i64 {
        text.parse::<jiff::Timestamp>().unwrap().as_millisecond()
    }

    fn following(cron: &ZonedCron, from: &str, count: usize) -> Vec<String> {
        let mut time = at(from);
        let next = |_| {
            time = cron.after(time).unwrap();
            jiff::Timestamp::from_millisecond(time).unwrap().to_string()
        };
        (0..count).map(next).collect()
    }

    #[test]
    fn a_cron_expression_comes_when_it_says() {
        for (cron, from, next) in [
            ("* * * * *", "2026-12-23T10:00:30Z", "2026-12-23T10:01:00Z"),
            ("0 9 * * *", "2026-12-23T09:00:00Z", "2026-12-24T09:00:00Z"),
            (
                "*/20 8-10,22 * * *",
                "2026-12-23T10:41:00Z",
                "2026-12-23T22:00:00Z",
            ),
            (
                "5/20 * * * *",
                "2026-12-23T10:46:00Z",
                "2026-12-23T11:05:00Z",
            ),
            (
                "30 6 1 jan,JUL *",
                "2026-12-23T00:00:00Z",
                "2027-01-01T06:30:00Z",
            ),
            (
                "0 0 * * MON-fri",
                "2026-12-25T12:00:00Z",
                "2026-12-28T00:00:00Z",
            ),
            (
                "0 0 * * SUN",
                "2026-12-23T00:00:00Z",
                "2026-12-27T00:00:00Z",
            ),
            ("0 0 31 * *", "2026-12-31T00:00:00Z", "2027-01-31T00:00:00Z"),
            (
                "0 0 29 FEB *",
                "2096-03-01T00:00:00Z",
                "2104-02-29T00:00:00Z",
            ),
        ] {
            assert_eq!(
                following(&Cron::parse(cron).unwrap().into(), from, 1),
                [next],
                "{cron}"
            );
        }
    }

    const BOTH: [&str; 25] = [
        "0 0 31W JAN *",
        "0 0 30W MAR-NOV *",
        "0 9 * * MON-FRI",
        "0 9 * * mon-fri",
        "0  9 * * *",
        "0 9 * JAN,JUL *",
        "*/7 * * * *",
        "5-59/10 * * * *",
        "0 9 L * *",
        "0 9 LW * *",
        "0 9 15W * *",
        "0 9 L-3 * *",
        "0 9 1W * *",
        "0 9 * * FRIL",
        "0 9 * * friL",
        "0 9 * * FRI#2",
        "0 9 * * FRI#5",
        "5/15 * * * *",
        "0 9 * * MON/2",
        "0 0 29 2 *",
        "0 0 31 2,3 *",
        "*/59 */23 * * *",
        "0 0 */30 * *",
        "0 0 1 */11 *",
        "0 0 * * */6",
    ];

    const ONLY_CLOUDFLARE: [&str; 29] = [
        " 0 9 * * *",
        "0 9 * * * ",
        "0 0 31W * *",
        "0 0 30W JAN-MAR *",
        "0 0 29W * *",
        "0 0 29W 2 *",
        "0 9 * * SAT-MON",
        "0 22-2 * * *",
        "50-10 9 * * *",
        "0 9 28-3 * *",
        "0 9 * NOV-FEB *",
        "0 9 * * MON,*",
        "0 9 * * 6L",
        "0 9 * * 6#2",
        "0 9 * * L",
        "0 9 1 * MON",
        "0 9 L * FRI",
        "0 9 */2 * MON",
        "0 9 1-7 * MON",
        "0 9 * * 1",
        "0 9 * * 7",
        "0 0 30 2 *",
        "0 0 31 4 *",
        "0 0 31 2,4 *",
        "0 0 30W 2 *",
        "0 0 L-29 2 *",
        "0 0 L-30 4 *",
        "0 0 L-3W * *",
        "0 0 0001 * *",
    ];

    const NEITHER: [&str; 31] = [
        "0 9 * * *,MON",
        "0 9 1,L * *",
        "0 9 1,15W * *",
        "0 9 W * *",
        "0 9 WL * *",
        "0 9 l * *",
        "0 9 15w * *",
        "0 9 L-0 * *",
        "0 9 L-31 * *",
        "0 9 * * FRI#6",
        "0 9 * * FRI#0",
        "0 9 * * FRIl",
        "0 9 * * MON,FRI#2",
        "0 9 * * MONL,FRIL",
        "0 9 * * 0",
        "0 9 * * 8",
        "*/0 * * * *",
        "*/60 * * * *",
        "0 */24 * * *",
        "0 0 */31 * *",
        "0 0 1 */12 *",
        "0 0 * * */7",
        "61 9 * * *",
        "0 24 * * *",
        "0 9 0 * *",
        "0 9 * 13 *",
        "0 9 * *",
        "0 0 9 * * *",
        "? 9 * * *",
        "0 9 ? * MON",
        "",
    ];

    // https://github.com/cloudflare/saffron
    fn judge(text: &str) -> Option<saffron::Cron> {
        text.trim()
            .parse::<saffron::parse::CronExpr>()
            .ok()
            .map(saffron::Cron::new)
    }

    #[test]
    fn cloudflare_takes_whatever_cron_takes() {
        for (all, ours, theirs) in [
            (&BOTH[..], true, true),
            (&ONLY_CLOUDFLARE[..], false, true),
            (&NEITHER[..], false, false),
        ] {
            for text in all {
                assert_eq!(Cron::parse(*text).is_ok(), ours, "{text}");
                assert_eq!(judge(text).is_some(), theirs, "{text}");
            }
        }
    }

    #[test]
    fn each_form_is_due_when_cloudflare_says() {
        let months = [
            "*",
            "FEB",
            "NOV-DEC,JAN-FEB",
            "*/5",
            "APR,JUN",
            "JAN,MAR,DEC",
        ];
        let days = [
            "*",
            "1,15",
            "28-31,1-3",
            "*/9",
            "L",
            "L-3",
            "LW",
            "1W",
            "15W",
            "28W",
            "29W",
            "30W",
            "31W",
        ];
        let weekdays = ["MON-FRI", "SAT,SUN-MON", "WED/2", "FRIL", "SUN#1", "MON#5"];
        let days = days.map(|day| format!("{day} MONTH *"));
        let weekdays = weekdays.map(|weekday| format!("* MONTH {weekday}"));
        let mut compared = 0;
        for day in days.iter().chain(&weekdays) {
            for month in months {
                for time in ["0 9", "50-59,0-10 22-23,0-2"] {
                    let text = format!("{time} {}", day.replace("MONTH", month));
                    let Ok(ours) = Cron::parse(&*text) else {
                        continue;
                    };
                    let from = 1_798_000_000;
                    let theirs = judge(&text).expect(&text);
                    let theirs =
                        theirs.iter_after(chrono::DateTime::from_timestamp(from, 0).unwrap());
                    let mut time = from * 1000;
                    for theirs in theirs.take(60) {
                        time = ZonedCron::from(ours.clone()).after(time).unwrap();
                        assert_eq!(time, theirs.timestamp() * 1000, "{text}");
                        compared += 1;
                    }
                }
            }
        }
        assert!(compared > 8_000, "{compared}");
    }

    #[test]
    fn special_days_come_when_a_calendar_says() {
        for (cron, days) in [
            ("0 0 L * *", ["2026-12-31", "2027-01-31", "2027-02-28"]),
            ("0 0 L-3 * *", ["2026-12-28", "2027-01-28", "2027-02-25"]),
            ("0 0 LW * *", ["2026-12-31", "2027-01-29", "2027-02-26"]),
            ("0 0 15W * *", ["2027-01-15", "2027-02-15", "2027-03-15"]),
            (
                "0 0 15W MAY,AUG *",
                ["2027-05-14", "2027-08-16", "2028-05-15"],
            ),
            (
                "0 0 1W MAY,AUG *",
                ["2027-05-03", "2027-08-02", "2028-05-01"],
            ),
            (
                "0 0 31W JAN,JUL *",
                ["2027-01-29", "2027-07-30", "2028-01-31"],
            ),
            (
                "0 0 31W JUL-AUG *",
                ["2027-07-30", "2027-08-31", "2028-07-31"],
            ),
            ("0 0 * * FRIL", ["2026-12-25", "2027-01-29", "2027-02-26"]),
            ("0 0 * * FRI#5", ["2027-01-29", "2027-04-30", "2027-07-30"]),
            ("0 0 * * TUE#5", ["2026-12-29", "2027-03-30", "2027-06-29"]),
            (
                "0 0 * FEB FRI#5",
                ["2036-02-29", "2064-02-29", "2092-02-29"],
            ),
            ("0 0 29 FEB *", ["2028-02-29", "2032-02-29", "2036-02-29"]),
        ] {
            let days = days.map(|day| format!("{day}T00:00:00Z"));
            let ours = Cron::parse(cron).unwrap().into();
            assert_eq!(following(&ours, "2026-12-23T00:00:00Z", 3), days, "{cron}");
        }
    }

    #[test]
    fn a_time_the_clocks_skip_runs_later_and_one_that_comes_twice_runs_once() {
        let stockholm = |cron: &str| Cron::parse(cron).unwrap().zone("Europe/Stockholm");
        let nine = stockholm("0 9 * * *");
        let days = [
            "2027-03-27T08:00:00Z",
            "2027-03-28T07:00:00Z",
            "2027-03-29T07:00:00Z",
        ];
        assert_eq!(following(&nine, "2027-03-27T00:00:00Z", 3), days);

        let skipped = stockholm("30 2 * * *");
        let days = [
            "2027-03-27T01:30:00Z",
            "2027-03-28T01:30:00Z",
            "2027-03-29T00:30:00Z",
        ];
        assert_eq!(following(&skipped, "2027-03-27T00:00:00Z", 3), days);
        let days = [
            "2027-10-30T00:30:00Z",
            "2027-10-31T00:30:00Z",
            "2027-11-01T01:30:00Z",
        ];
        assert_eq!(following(&skipped, "2027-10-30T00:00:00Z", 3), days);

        let hourly = stockholm("0 * * * *");
        for from in ["2027-03-27T23:30:00Z", "2027-10-30T22:30:00Z"] {
            let all = following(&hourly, from, 5);
            let first = at(&all[0]);
            let hours = (0..5).map(|hour| first + hour * 60 * MINUTE);
            assert!(all.iter().map(|all| at(all)).eq(hours), "{all:?}");
        }
        let kathmandu = Cron::parse("0 0 * * *").unwrap().zone("Asia/Kathmandu");
        assert_eq!(
            following(&kathmandu, "2026-12-23T00:00:00Z", 1),
            ["2026-12-23T18:15:00Z"]
        );
    }

    #[test]
    fn one_that_is_wrong_says_why() {
        for (cron, why) in [
            (
                "0 0 31W * *",
                "some of its months have no day 31: write LW for the last weekday, or name the months",
            ),
            (
                "0 0 29W FEB *",
                "some of its months can lack a day 29: write LW for the last weekday, or name the months",
            ),
            (
                "0 0 * * SAT-MON",
                "Cloudflare runs SAT-MON too early: write SAT,SUN-MON",
            ),
            (
                "0 0 1 nov-jan *",
                "Cloudflare runs nov-jan too early: write nov-DEC,jan",
            ),
            (
                "0 0 1,28-3 * *",
                "Cloudflare runs 28-3 too early: write 28-31,1-3",
            ),
            (
                "0 22-2/2 * * *",
                "Cloudflare runs 22-2 too early: write its values as a list",
            ),
            ("é * * * *", "a minute is 0 to 59"),
            (
                "0 22-2 * * *",
                "Cloudflare runs 22-2 too early: write 22-23,0-2",
            ),
            (
                "0 9 * *",
                "it is five fields with spaces between them: minute, hour, day of the month, month and weekday",
            ),
            ("61 9 * * *", "a minute is 0 to 59"),
            ("1, 9 * * *", "a minute is 0 to 59"),
            (
                "0 9 1,L * *",
                "a day of the month is 1 to 31, or alone L, L-3, LW or 15W",
            ),
            (
                "0 9 1000 * *",
                "a day of the month is 1 to 31, or alone L, L-3, LW or 15W",
            ),
            ("0 9 1 JUNE *", "a month is 1 to 12, or JAN to DEC"),
            (
                "0 9 * * 1",
                "a weekday is a name, SUN to SAT, or alone FRIL or FRI#1 to FRI#5: 1 is Sunday in a Worker's cron trigger and Monday elsewhere",
            ),
            (
                "0 9 1 * MON",
                "it names a day of the month and a weekday, which some read as both and some as either: use two of them",
            ),
            (
                "*/0 * * * *",
                "a step is above 0 and shorter than its field",
            ),
            ("*/ * * * *", "a step is above 0 and shorter than its field"),
            (
                "0 0 30 2 *",
                "it never comes, since none of its months has that day",
            ),
            (
                "0 0 31 FEB,APR,JUN,SEP,NOV *",
                "it never comes, since none of its months has that day",
            ),
        ] {
            let wrong = Cron::parse(cron).unwrap_err().to_string();
            assert_eq!(wrong, format!("the cron expression {cron:?}: {why}"));
        }
        let nowhere = Cron::parse("0 9 * * *")
            .unwrap()
            .zone("Europe/Nowhere")
            .after(0);
        assert_eq!(
            nowhere.unwrap_err().to_string(),
            "there is no time zone \"Europe/Nowhere\": write one such as Europe/Stockholm"
        );
    }
}
