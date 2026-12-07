//! Cron expressions for schedules (DESIGN.md section 16.20): parse five fields, find the next
//! due time, and say the expression in words, so a schedule's "when" is never only cron.
//!
//! Fields: minute (0-59), hour (0-23), day of month (1-31), month (1-12 or jan-dec), day of
//! week (0-7 or sun-sat; 0 and 7 are Sunday). Each takes `*`, a number, `a-b`, a list `a,b`
//! and a step `*/n` or `a-b/n`. `@hourly`, `@daily`, `@weekly`, `@monthly` and `@yearly` stand
//! for their usual fields. When both day fields are restricted a day matches either, as in
//! every cron.

use time::{Duration, OffsetDateTime, Time};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Cron {
    minute: u64,
    hour: u32,
    /// Bit 1 to 31.
    dom: u32,
    /// Bit 1 to 12.
    month: u16,
    /// Bit 0 (Sunday) to 6.
    dow: u8,
    dom_all: bool,
    dow_all: bool,
}

const MONTHS: [&str; 12] = [
    "jan", "feb", "mar", "apr", "may", "jun", "jul", "aug", "sep", "oct", "nov", "dec",
];
const DAYS: [&str; 7] = ["sun", "mon", "tue", "wed", "thu", "fri", "sat"];

/// How far ahead a due time is looked for: a 29 February can be 8 years away.
const LOOKAHEAD_DAYS: i64 = 8 * 366;

impl Cron {
    pub fn parse(text: &str) -> Result<Cron, String> {
        let text = text.trim();
        let expanded = match text {
            "@hourly" => "0 * * * *",
            "@daily" | "@midnight" => "0 0 * * *",
            "@weekly" => "0 0 * * 0",
            "@monthly" => "0 0 1 * *",
            "@yearly" | "@annually" => "0 0 1 1 *",
            other => other,
        };
        let fields: Vec<&str> = expanded.split_whitespace().collect();
        let [minute, hour, dom, month, dow] = fields[..] else {
            return Err(format!(
                "{text:?} is not cron: give 5 fields, minute hour day-of-month month day-of-week \
                 (\"0 2 * * 1-5\" is 02:00 on weekdays)"
            ));
        };
        let dow_bits = field(dow, 0, 7, &DAYS, "day of week")?;
        // 7 is Sunday too.
        let dow_bits = (dow_bits | (dow_bits >> 7)) & 0x7f;
        Ok(Cron {
            minute: field(minute, 0, 59, &[], "minute")?,
            hour: field(hour, 0, 23, &[], "hour")? as u32,
            dom: field(dom, 1, 31, &[], "day of month")? as u32,
            month: field(month, 1, 12, &MONTHS, "month")? as u16,
            dow: dow_bits as u8,
            dom_all: dom == "*",
            dow_all: dow == "*",
        })
    }

    fn day_matches(&self, t: OffsetDateTime) -> bool {
        if self.month & (1 << u8::from(t.month())) == 0 {
            return false;
        }
        let dom = self.dom & (1 << t.day()) != 0;
        let dow = self.dow & (1 << t.weekday().number_days_from_sunday()) != 0;
        match (self.dom_all, self.dow_all) {
            (true, true) => true,
            (false, true) => dom,
            (true, false) => dow,
            (false, false) => dom || dow,
        }
    }

    /// The first due time after `after`, in its offset. `None` for an expression that never
    /// comes due, such as 31 February.
    pub fn next_after(&self, after: OffsetDateTime) -> Option<OffsetDateTime> {
        let start =
            after.replace_second(0).ok()?.replace_nanosecond(0).ok()? + Duration::minutes(1);
        let first_day = start.replace_time(Time::MIDNIGHT);
        for d in 0..LOOKAHEAD_DAYS {
            let day = first_day + Duration::days(d);
            if !self.day_matches(day) {
                continue;
            }
            for h in 0..24u8 {
                if self.hour & (1 << h) == 0 {
                    continue;
                }
                for m in 0..60u8 {
                    if self.minute & (1 << m) == 0 {
                        continue;
                    }
                    let t = day.replace_time(Time::from_hms(h, m, 0).ok()?);
                    if t >= start {
                        return Some(t);
                    }
                }
            }
        }
        None
    }

    /// The expression in words: "at 02:00 on Mon-Fri", "every 15 minutes".
    pub fn describe(&self) -> String {
        let minutes = bits(self.minute, 0, 59);
        let hours = bits(u64::from(self.hour), 0, 23);
        let all_hours = hours.len() == 24;
        let time = if minutes.len() == 60 && all_hours {
            "every minute".to_owned()
        } else if let Some(n) = step_from_zero(&minutes, 60).filter(|_| all_hours) {
            format!("every {n} minutes")
        } else if minutes.len() == 1 && all_hours {
            format!("every hour at :{:02}", minutes[0])
        } else if minutes.len() * hours.len() <= 6 {
            let times: Vec<String> = hours
                .iter()
                .flat_map(|h| minutes.iter().map(move |m| format!("{h:02}:{m:02}")))
                .collect();
            format!("at {}", times.join(", "))
        } else {
            format!(
                "at minute {} of hour {}",
                ranges(&minutes, |n| n.to_string()),
                ranges(&hours, |n| n.to_string())
            )
        };
        let name_day = |n: u8| {
            let d = DAYS[usize::from(n)];
            format!("{}{}", d[..1].to_uppercase(), &d[1..])
        };
        let dows = bits(u64::from(self.dow), 0, 6);
        let doms = bits(u64::from(self.dom), 1, 31);
        let day = match (self.dom_all, self.dow_all) {
            (true, true) => "every day".to_owned(),
            (true, false) => format!("on {}", ranges(&dows, name_day)),
            (false, true) => format!("on day {} of the month", ranges(&doms, |n| n.to_string())),
            (false, false) => format!(
                "on day {} of the month or on {}",
                ranges(&doms, |n| n.to_string()),
                ranges(&dows, name_day)
            ),
        };
        let months = bits(u64::from(self.month), 1, 12);
        let month = if months.len() == 12 {
            String::new()
        } else {
            let name = |n: u8| {
                let m = MONTHS[usize::from(n) - 1];
                format!("{}{}", m[..1].to_uppercase(), &m[1..])
            };
            format!(" in {}", ranges(&months, name))
        };
        // "every 15 minutes" needs no "every day" after it.
        if day == "every day" && time.starts_with("every") {
            format!("{time}{month}")
        } else {
            format!("{time} {day}{month}")
        }
    }
}

/// One field as a bit set over `lo..=hi`.
fn field(text: &str, lo: u8, hi: u8, names: &[&str], what: &str) -> Result<u64, String> {
    let bad = |why: &str| format!("cron {what} {text:?}: {why}");
    let value = |s: &str| -> Result<u8, String> {
        let lower = s.to_ascii_lowercase();
        if let Some(i) = names.iter().position(|n| *n == lower) {
            // Month names count from 1, day names from 0.
            return Ok(i as u8 + lo);
        }
        let n: u8 = s
            .parse()
            .map_err(|_| bad(&format!("{s} is not a number")))?;
        if n < lo || n > hi {
            return Err(bad(&format!("{n} is outside {lo}-{hi}")));
        }
        Ok(n)
    };
    let mut set = 0u64;
    for part in text.split(',') {
        let (range, step) = match part.split_once('/') {
            Some((r, s)) => {
                let step: u8 = s.parse().map_err(|_| bad("the step is not a number"))?;
                if step == 0 {
                    return Err(bad("a step of 0"));
                }
                (r, step)
            }
            None => (part, 1),
        };
        let (a, b) = if range == "*" {
            (lo, hi)
        } else if let Some((a, b)) = range.split_once('-') {
            let (a, b) = (value(a)?, value(b)?);
            if a > b {
                return Err(bad(&format!("{a}-{b} runs backwards")));
            }
            (a, b)
        } else {
            let a = value(range)?;
            // `5/15` is from 5 to the end, every 15.
            (a, if step > 1 { hi } else { a })
        };
        let mut n = a;
        while n <= b {
            set |= 1 << n;
            n = match n.checked_add(step) {
                Some(n) => n,
                None => break,
            };
        }
    }
    Ok(set)
}

fn bits(set: u64, lo: u8, hi: u8) -> Vec<u8> {
    (lo..=hi).filter(|n| set & (1 << n) != 0).collect()
}

/// `n` when `values` are 0, n, 2n, ... below `span`.
fn step_from_zero(values: &[u8], span: u8) -> Option<u8> {
    let n = *values.get(1)?;
    let expected: Vec<u8> = (0..span).step_by(usize::from(n)).collect();
    (values.first() == Some(&0) && values == expected && values.len() > 2).then_some(n)
}

/// `1-5`, `1,3,5`, `Mon-Fri`: runs of 3 or more as a range.
fn ranges(values: &[u8], name: impl Fn(u8) -> String) -> String {
    let mut out: Vec<String> = Vec::new();
    let mut i = 0;
    while i < values.len() {
        let mut j = i;
        while j + 1 < values.len() && values[j + 1] == values[j] + 1 {
            j += 1;
        }
        if j - i >= 2 {
            out.push(format!("{}-{}", name(values[i]), name(values[j])));
        } else {
            out.extend(values[i..=j].iter().map(|v| name(*v)));
        }
        i = j + 1;
    }
    out.join(", ")
}

#[cfg(test)]
mod tests {
    use super::*;
    use time::macros::datetime;

    fn next(cron: &str, after: OffsetDateTime) -> Option<OffsetDateTime> {
        Cron::parse(cron).ok()?.next_after(after)
    }

    #[test]
    fn finds_the_next_due_time() {
        // Monday 7 December 2026, 09:40.
        let now = datetime!(2026-12-07 09:40 +7);
        assert_eq!(
            next("0 2 * * 1-5", now),
            Some(datetime!(2026-12-08 02:00 +7))
        );
        assert_eq!(
            next("*/15 * * * *", now),
            Some(datetime!(2026-12-07 09:45 +7))
        );
        assert_eq!(
            next("40 9 * * *", now),
            Some(datetime!(2026-12-08 09:40 +7))
        );
        // Friday 02:00 to Monday: the weekend is skipped.
        assert_eq!(
            next("0 2 * * mon-fri", datetime!(2026-12-11 02:00 +7)),
            Some(datetime!(2026-12-14 02:00 +7))
        );
        assert_eq!(next("@monthly", now), Some(datetime!(2027-01-01 00:00 +7)));
        assert_eq!(
            next("0 0 29 2 *", now),
            Some(datetime!(2028-02-29 00:00 +7))
        );
        assert_eq!(next("0 0 31 2 *", now), None);
        // Sunday as 7.
        assert_eq!(next("0 8 * * 7", now), Some(datetime!(2026-12-13 08:00 +7)));
    }

    #[test]
    fn says_when_in_words() {
        let say = |c: &str| Cron::parse(c).map(|c| c.describe()).unwrap_or_default();
        assert_eq!(say("0 2 * * 1-5"), "at 02:00 on Mon-Fri");
        assert_eq!(say("*/15 * * * *"), "every 15 minutes");
        assert_eq!(say("30 * * * *"), "every hour at :30");
        assert_eq!(say("0 9,17 * * *"), "at 09:00, 17:00 every day");
        assert_eq!(say("0 0 1 * *"), "at 00:00 on day 1 of the month");
        assert_eq!(say("0 8 * * sat,sun"), "at 08:00 on Sun, Sat");
        assert_eq!(
            say("0 0 1 1,7 *"),
            "at 00:00 on day 1 of the month in Jan, Jul"
        );
        assert_eq!(say("* * * * *"), "every minute");
    }

    #[test]
    fn refuses_what_is_not_cron() {
        for bad in [
            "0 2 * *",
            "61 * * * *",
            "0 2 * * 1-",
            "*/0 * * * *",
            "0 5-2 * * *",
            "daily",
        ] {
            assert!(Cron::parse(bad).is_err(), "{bad} parsed");
        }
    }
}
