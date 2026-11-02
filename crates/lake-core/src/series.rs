//! A station's daily water levels, and how they are put together from the
//! approved (HYDAT) record and the provisional real-time record.

use crate::calc::median;
use crate::csv::Csv;
use crate::dates::{parse_datetime, parse_iso};
use std::collections::BTreeMap;

/// Daily levels: `t` day numbers (sorted), `v` levels in metres, `p` provisional flags.
#[derive(Clone, Debug, Default)]
pub struct Series {
    pub t: Vec<i64>,
    pub v: Vec<f64>,
    pub p: Vec<bool>,
}

/// The level on one day.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Level {
    pub v: f64,
    /// a reading that day (rather than interpolated)
    pub measured: bool,
    /// the reading is provisional real-time data
    pub prov: bool,
}

impl Level {
    pub fn source(&self) -> Source {
        match (self.measured, self.prov) {
            (false, _) => Source::Interpolated,
            (true, false) => Source::Measured,
            (true, true) => Source::MeasuredProvisional,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Source {
    Measured,
    MeasuredProvisional,
    Interpolated,
}

impl Source {
    pub fn as_str(&self) -> &'static str {
        match self {
            Source::Measured => "measured",
            Source::MeasuredProvisional => "measured (provisional)",
            Source::Interpolated => "interpolated",
        }
    }
}

impl Series {
    pub fn len(&self) -> usize {
        self.t.len()
    }
    pub fn is_empty(&self) -> bool {
        self.t.is_empty()
    }
    pub fn first(&self) -> i64 {
        self.t[0]
    }
    pub fn last(&self) -> i64 {
        self.t[self.t.len() - 1]
    }
    pub fn latest(&self) -> f64 {
        self.v[self.v.len() - 1]
    }

    /// The level on day `t`: the reading if there is one, otherwise a straight
    /// line between the readings either side. `None` outside the record.
    pub fn level_on(&self, t: i64) -> Option<Level> {
        if self.is_empty() || t < self.first() || t > self.last() {
            return None;
        }
        match self.t.binary_search(&t) {
            Ok(i) => Some(Level { v: self.v[i], measured: true, prov: self.p[i] }),
            Err(i) => {
                let (t0, t1) = (self.t[i - 1], self.t[i]);
                let (v0, v1) = (self.v[i - 1], self.v[i]);
                let f = (t - t0) as f64 / (t1 - t0) as f64;
                Some(Level { v: v0 + (v1 - v0) * f, measured: false, prov: false })
            }
        }
    }
}

/// Default spike limit (m). Loose, because a station can be a river that genuinely rises fast.
pub const DEFAULT_SPIKE_M: f64 = 5.0;

/// Collects approved daily means and real-time readings, then merges them.
/// Approved data always wins; real-time data only fills days it doesn't cover.
///
/// Real-time sensors sometimes send garbage (Muriel Lake read 913.5 m on
/// 2026-10-30 while it sat at 555.79 m), so real-time readings further than
/// `spike_m` from their day's median are dropped, and so are real-time days
/// further than `spike_m` from the median of the three days either side.
pub struct Loader {
    pub approved: BTreeMap<i64, f64>,
    realtime: BTreeMap<i64, Vec<f64>>,
    pub spike_m: f64,
}

impl Default for Loader {
    fn default() -> Loader {
        Loader { approved: BTreeMap::new(), realtime: BTreeMap::new(), spike_m: DEFAULT_SPIKE_M }
    }
}

impl Loader {
    pub fn new() -> Loader {
        Loader::default()
    }

    /// A loader with a tighter (or looser) spike limit, in metres.
    pub fn with_spike_limit(spike_m: f64) -> Loader {
        Loader { spike_m, ..Loader::default() }
    }

    /// A page of daily means as CSV with DATE and LEVEL columns
    /// (the GeoMet `hydrometric-daily-mean` collection). Returns the number of rows on the page.
    pub fn add_daily_mean_csv(&mut self, text: &str) -> usize {
        let csv = Csv::parse(text);
        let (dc, lc) = (csv.col("DATE"), csv.col("LEVEL"));
        for row in &csv.rows {
            let (d, l) = (Csv::get(row, dc), Csv::get(row, lc));
            if let (Some(t), Ok(v)) = (parse_iso(d), l.parse::<f64>()) {
                if v.is_finite() {
                    self.approved.insert(t, v);
                }
            }
        }
        csv.rows.len()
    }

    /// One real-time reading taken at `secs` (UTC). It is counted on the local
    /// standard-time day, `offset_days` behind UTC (7/24 for Alberta).
    /// Readings on or after day `before` are skipped.
    pub fn add_reading(&mut self, secs: f64, level: f64, offset_days: f64, before: Option<i64>) -> bool {
        if !level.is_finite() {
            return false;
        }
        let day = (secs / 86_400.0 - offset_days).floor() as i64;
        if before.is_some_and(|b| day >= b) {
            return false;
        }
        self.realtime.entry(day).or_default().push(level);
        true
    }

    /// Real-time CSV from the GeoMet `hydrometric-realtime` collection
    /// (DATETIME and LEVEL columns). Returns the number of rows.
    pub fn add_realtime_csv(&mut self, text: &str, offset_days: f64) -> usize {
        let csv = Csv::parse(text);
        let (tc, lc) = (csv.col("DATETIME"), csv.col("LEVEL"));
        for row in &csv.rows {
            if let (Some(s), Ok(v)) = (parse_datetime(Csv::get(row, tc)), Csv::get(row, lc).parse::<f64>()) {
                self.add_reading(s, v, offset_days, None);
            }
        }
        csv.rows.len()
    }

    /// Real-time CSV from WaterOffice (`real_time_data/csv/inline`: the time
    /// is the 2nd column, the value the 4th). Returns the number of readings used.
    pub fn add_wateroffice_csv(&mut self, text: &str, offset_days: f64, before: i64) -> usize {
        let csv = Csv::parse(text);
        let mut n = 0;
        for row in &csv.rows {
            if row.len() < 4 {
                continue;
            }
            if let (Some(s), Ok(v)) = (parse_datetime(row[1].trim()), row[3].trim().parse::<f64>()) {
                if self.add_reading(s, v, offset_days, Some(before)) {
                    n += 1;
                }
            }
        }
        n
    }

    pub fn approved_until(&self) -> Option<i64> {
        self.approved.keys().next_back().copied()
    }

    pub fn is_empty(&self) -> bool {
        self.approved.is_empty() && self.realtime.is_empty()
    }

    /// Real-time daily means, after dropping readings further than `spike_m`
    /// from their day's median.
    fn realtime_days(&self) -> BTreeMap<i64, f64> {
        let lim = self.spike_m;
        self.realtime
            .iter()
            .map(|(&t, vals)| {
                // a real reading (the lower middle one), so at least one reading always survives
                let mut sorted = vals.clone();
                sorted.sort_by(|a, b| a.total_cmp(b));
                let mid = sorted[(sorted.len() - 1) / 2];
                let good: Vec<f64> = vals.iter().copied().filter(|v| (v - mid).abs() <= lim).collect();
                (t, good.iter().sum::<f64>() / good.len() as f64)
            })
            .collect()
    }

    /// The merged series, and the first day filled from real-time data (if any).
    pub fn finish(&self) -> (Series, Option<i64>) {
        let (s, rt_from, _) = self.finish_with_spikes();
        (s, rt_from)
    }

    /// Like [`Loader::finish`], also returning the real-time days dropped as spikes:
    /// further than `spike_m` from the median of the three days either side.
    pub fn finish_with_spikes(&self) -> (Series, Option<i64>, Vec<(i64, f64)>) {
        let mut all: BTreeMap<i64, (f64, bool)> = self.approved.iter().map(|(&t, &v)| (t, (v, false))).collect();
        for (t, v) in self.realtime_days() {
            all.entry(t).or_insert((v, true));
        }
        let days: Vec<(i64, (f64, bool))> = all.into_iter().collect();
        let mut s = Series::default();
        let (mut rt_from, mut spikes) = (None, Vec::new());
        for (i, &(t, (v, p))) in days.iter().enumerate() {
            if p {
                let near: Vec<f64> = (i.saturating_sub(3)..(i + 4).min(days.len()))
                    .filter(|&j| j != i)
                    .map(|j| days[j].1 .0)
                    .collect();
                if !near.is_empty() && (v - median(&near)).abs() > self.spike_m {
                    spikes.push((t, v));
                    continue;
                }
                rt_from = Some(rt_from.map_or(t, |r: i64| r.min(t)));
            }
            s.t.push(t);
            s.v.push(v);
            s.p.push(p);
        }
        (s, rt_from, spikes)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dates::day;

    #[test]
    fn merge_and_interpolate() {
        let mut l = Loader::new();
        assert_eq!(l.add_daily_mean_csv("x,y,DATE,LEVEL\n1,2,2020-01-01,10\n1,2,2020-01-05,14\n1,2,2020-01-06,\n"), 3);
        // Alberta: 7 h behind UTC. 06:00Z on Jan 6 is still Jan 5 locally (approved wins);
        // 08:00Z and 10:00Z on Jan 6 average to 15 on Jan 6.
        let off = 7.0 / 24.0;
        let at = |d: i64, h: f64| d as f64 * 86_400.0 + h * 3600.0;
        l.add_reading(at(day(2020, 1, 6), 6.0), 99.0, off, None);
        l.add_reading(at(day(2020, 1, 6), 8.0), 14.0, off, None);
        l.add_reading(at(day(2020, 1, 6), 10.0), 16.0, off, None);
        let (s, rt_from) = l.finish();
        assert_eq!(s.t, vec![day(2020, 1, 1), day(2020, 1, 5), day(2020, 1, 6)]);
        assert_eq!(s.v, vec![10.0, 14.0, 15.0]);
        assert_eq!(s.p, vec![false, false, true]);
        assert_eq!(rt_from, Some(day(2020, 1, 6)));
        assert_eq!(l.approved_until(), Some(day(2020, 1, 5)));
        let m = s.level_on(day(2020, 1, 2)).unwrap();
        assert_eq!((m.v, m.measured), (11.0, false));
        assert_eq!(s.level_on(day(2020, 1, 6)).unwrap().source(), Source::MeasuredProvisional);
        assert!(s.level_on(day(2019, 12, 31)).is_none());
    }

    #[test]
    fn spikes() {
        // 913.5 m on 2026-10-30 at Muriel Lake: one bad reading in a day, and one all-bad day
        let off = 7.0 / 24.0;
        let at = |d: i64, h: f64| d as f64 * 86_400.0 + h * 3600.0;
        let mut l = Loader::with_spike_limit(0.5);
        for d in day(2026, 10, 20)..=day(2026, 11, 2) {
            for h in [8.0, 12.0, 16.0, 20.0] {
                let bad = (d == day(2026, 10, 30) && h == 12.0) || d == day(2026, 10, 25);
                l.add_reading(at(d, h), if bad { 913.5 } else { 555.79 }, off, None);
            }
        }
        let (s, _, dropped) = l.finish_with_spikes();
        assert_eq!(dropped, vec![(day(2026, 10, 25), 913.5)]);
        assert!(s.v.iter().all(|&v| (v - 555.79).abs() < 1e-9));
        assert_eq!(s.len(), 13);
        // approved data is never filtered
        let mut l = Loader::new();
        l.add_daily_mean_csv("DATE,LEVEL\n2020-01-01,10\n2020-01-02,500\n2020-01-03,10\n");
        assert_eq!(l.finish().0.v, vec![10.0, 500.0, 10.0]);
    }

    #[test]
    fn wateroffice() {
        let mut l = Loader::new();
        let text = "ID,Date,Parameter/Paramètre,Value/Valeur\n06AC007,2020-01-31T08:00:00Z,46,5\n06AC007,2020-02-01T07:00:00Z,46,6\n";
        assert_eq!(l.add_wateroffice_csv(text, 7.0 / 24.0, day(2020, 2, 1)), 1);
    }
}
