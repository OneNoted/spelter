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

/// When a job runs again and again: minute, hour, day of the month, month and
/// weekday, in UTC or in a [time zone](https://www.iana.org/time-zones). The
/// compiler reads what [`cron!`](super::cron!) is given:
///
/// ```
/// use spelter_cloudflare::durable::{Cron, cron};
///
/// let nine = cron!("0 9 * * MON-FRI", "Europe/Stockholm");
/// # fn of(user: (&str, &str)) -> spelter::Result<Cron> {
/// let theirs = Cron::parse(user.0)?.zone(user.1);
/// # Ok(theirs)
/// # }
/// ```
///
/// Each field is `*`, a value, a range `1-5`, a list `1,15`, or any of them with
/// a step, `*/10`. A month can be written as `JAN`. **A weekday is written by its
/// name**, since a number means one day in a Worker's
/// [cron trigger](https://developers.cloudflare.com/workers/configuration/cron-triggers/#supported-cron-expressions)
/// and another almost everywhere else.
///
/// When the clocks go forward, a time they skip runs an hour later by the clock.
/// When they go back, a time that comes twice runs once, the first time. One with
/// `*` for the hour runs in every hour that passes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Cron {
    text: Cow<'static, str>,
    zone: Option<Cow<'static, str>>,
}

impl fmt::Display for Cron {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let zone = self.zone.as_deref().unwrap_or("UTC");
        write!(f, "{} in {zone}", self.text)
    }
}

impl Cron {
    #[doc(hidden)]
    pub const fn __checked(text: &'static str, zone: Option<&'static str>) -> Self {
        if let Err(why) = Times::read(text) {
            panic!("{}", why);
        }
        Cron {
            text: Cow::Borrowed(text),
            zone: match zone {
                Some(zone) => Some(Cow::Borrowed(zone)),
                None => None,
            },
        }
    }

    /// Read an expression that is known only while the program runs.
    pub fn parse(text: impl Into<String>) -> Result<Self> {
        let cron = Cron::stored(text.into(), None);
        cron.times().map(|_| cron)
    }

    /// In a time zone that is known only while the program runs. One that does not
    /// exist is an error when the job is scheduled.
    pub fn zone(mut self, name: impl Into<String>) -> Self {
        self.zone = Some(name.into().into());
        self
    }

    /// When it is due first after `time`.
    pub fn next(&self, time: SystemTime) -> Result<SystemTime> {
        let time = time.duration_since(UNIX_EPOCH).unwrap_or_default();
        let next = self.after(time.as_millis() as i64)?;
        Ok(UNIX_EPOCH + Duration::from_millis(next as u64))
    }

    pub(super) fn stored(text: String, zone: Option<String>) -> Self {
        Cron {
            text: text.into(),
            zone: zone.map(Cow::from),
        }
    }

    pub(super) fn into_parts(self) -> (String, Option<String>) {
        (self.text.into_owned(), self.zone.map(Cow::into_owned))
    }

    fn times(&self) -> Result<Times> {
        Times::read(&self.text)
            .map_err(|why| Error::invalid(format!("the cron expression {:?}: {why}", self.text)))
    }

    pub(super) fn after(&self, time: i64) -> Result<i64> {
        let times = self.times()?;
        let zone = self.zone.as_deref().map(Zone::of).transpose()?;
        let offset = |at: i64| zone.as_ref().map_or(Ok(0), |zone| zone.offset(at));
        let today = (time + offset(time)?).div_euclid(DAY);
        // 29 February can be eight years away.
        // https://en.wikipedia.org/wiki/Leap_year#Gregorian_calendar
        for day in (today - 1..today + 8 * 366).filter(|day| times.day(*day)) {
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
}

impl Times {
    const fn read(text: &str) -> std::result::Result<Self, &'static str> {
        let text = text.as_bytes();
        let (mut fields, mut all) = ([0; 5], [false; 5]);
        let (mut at, mut count) = (0, 0);
        loop {
            while at < text.len() && text[at].is_ascii_whitespace() {
                at += 1;
            }
            if at == text.len() {
                break;
            }
            let from = at;
            while at < text.len() && !text[at].is_ascii_whitespace() {
                at += 1;
            }
            if count < 5 {
                let one = text.split_at(at).0.split_at(from).1;
                all[count] = one.len() == 1 && one[0] == b'*';
                fields[count] = match field(one, &FIELDS[count]) {
                    Ok(bits) => bits,
                    Err(why) => return Err(why),
                };
            }
            count += 1;
        }
        let [minutes, hours, days, months, weekdays] = fields;
        if count != 5 {
            return Err("it has five fields: minute, hour, day of the month, month and weekday");
        }
        if !all[2] && !all[4] {
            return Err(
                "it names a day of the month and a weekday, which some read as both and some as either: use two jobs",
            );
        }
        let long = [31, 29, 31, 30, 31, 30, 31, 31, 30, 31, 30, 31];
        let mut month = 0;
        while months >> (month + 1) & 1 == 0 || days & ((2 << long[month]) - 1) == 0 {
            month += 1;
            if month == 12 {
                return Err("it never comes, since none of its months has that day");
            }
        }
        Ok(Times {
            minutes,
            hours,
            days,
            months,
            weekdays,
            every_hour: all[1],
        })
    }

    fn day(&self, days: i64) -> bool {
        let (_, month, day) = civil(days);
        let weekday = (days + 4).rem_euclid(7);
        self.months >> month & 1 == 1
            && self.days >> day & 1 == 1
            && self.weekdays >> weekday & 1 == 1
    }

    fn minutes(&self) -> impl Iterator<Item = i64> {
        let each = |bits: u64, up_to: i64| (0..up_to).filter(move |bit| bits >> bit & 1 == 1);
        let minutes = self.minutes;
        each(self.hours, 24)
            .flat_map(move |hour| each(minutes, 60).map(move |minute| hour * 60 + minute))
    }
}

struct Field {
    least: u64,
    most: u64,
    names: &'static [&'static str],
    takes: &'static str,
}

const fn takes(least: u64, most: u64, takes: &'static str) -> Field {
    Field {
        least,
        most,
        names: &[],
        takes,
    }
}

const FIELDS: [Field; 5] = [
    takes(0, 59, "a minute is 0 to 59"),
    takes(0, 23, "an hour is 0 to 23"),
    takes(1, 31, "a day of the month is 1 to 31"),
    Field {
        names: MONTHS,
        ..takes(1, 12, "a month is 1 to 12, or JAN to DEC")
    },
    Field {
        names: WEEKDAYS,
        ..takes(
            0,
            6,
            "a weekday is a name, SUN to SAT, since 1 is Sunday in a Worker's cron trigger and Monday elsewhere",
        )
    },
];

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
    let (rest, mut name) = (text.split_at(*at).1, 0);
    while name < field.names.len() {
        let known = field.names[name].as_bytes();
        if rest.len() >= 3 && rest.split_at(3).0.eq_ignore_ascii_case(known) {
            *at += 3;
            return Some(name as u64 + field.least);
        }
        name += 1;
    }
    match number(text, at) {
        Some(number) if field.most != 6 && field.least <= number && number <= field.most => {
            Some(number)
        }
        _ => None,
    }
}

const fn field(text: &[u8], field: &Field) -> std::result::Result<u64, &'static str> {
    let (mut bits, mut at) = (0, 0);
    loop {
        let (mut from, mut to) = (field.least, field.most);
        if !follows(text, &mut at, b'*') {
            let Some(first) = value(text, &mut at, field) else {
                return Err(field.takes);
            };
            from = first;
            if follows(text, &mut at, b'-') {
                let Some(last) = value(text, &mut at, field) else {
                    return Err(field.takes);
                };
                to = last;
            } else if at == text.len() || text[at] != b'/' {
                to = first;
            }
        }
        if from > to {
            return Err("a range ends before it begins");
        }
        let mut step = 1;
        if follows(text, &mut at, b'/') {
            step = match number(text, &mut at) {
                Some(step) if step > 0 => step,
                _ => return Err("a step is a number above 0"),
            };
        }
        while from <= to {
            bits |= 1 << from;
            from += step;
        }
        if at == text.len() {
            return Ok(bits);
        }
        if !follows(text, &mut at, b',') {
            return Err(field.takes);
        }
    }
}

/// Year, month and day of a day since 1970.
// https://howardhinnant.github.io/date_algorithms.html#civil_from_days
pub(super) fn civil(days: i64) -> (i64, i64, i64) {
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

    fn following(cron: &Cron, from: &str, count: usize) -> Vec<String> {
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
                following(&Cron::parse(cron).unwrap(), from, 1),
                [next],
                "{cron}"
            );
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
                "0 9 * *",
                "it has five fields: minute, hour, day of the month, month and weekday",
            ),
            ("61 9 * * *", "a minute is 0 to 59"),
            ("1, 9 * * *", "a minute is 0 to 59"),
            ("0 9 L * *", "a day of the month is 1 to 31"),
            ("0 9 15W * *", "a day of the month is 1 to 31"),
            ("0 9 1000 * *", "a day of the month is 1 to 31"),
            ("0 9 1 JUNE *", "a month is 1 to 12, or JAN to DEC"),
            (
                "0 9 * * 1",
                "a weekday is a name, SUN to SAT, since 1 is Sunday in a Worker's cron trigger and Monday elsewhere",
            ),
            (
                "0 9 1 * MON",
                "it names a day of the month and a weekday, which some read as both and some as either: use two jobs",
            ),
            ("0 17-9 * * *", "a range ends before it begins"),
            ("*/0 * * * *", "a step is a number above 0"),
            ("*/ * * * *", "a step is a number above 0"),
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
