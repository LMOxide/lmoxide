//! Rolling loot tables: the rules (chances, weighted entries rolled `rolls` times, `when`,
//! nested tables) in one place, for the game server (which turns the drops into client items)
//! and for the world editor's drop rates ([`simulate`]), so both roll the same way.

use std::collections::BTreeMap;

use serde::Serialize;

use crate::model::{LootBundle, LootEntry, LootTable, MinifigureSource};
use crate::record::Ref;
use crate::tunables::LootPower;
use crate::units::Range;

/// Tables nest at most this deep (a table naming itself stops there).
pub const MAX_DEPTH: u32 = 8;

/// One roll drops at most this many things (live tables drop a dozen at most; a table from the
/// world editor's working copy isn't reviewed yet, and `hearts: 4000000000` must not allocate
/// gigabytes).
pub const MAX_DROPS: usize = 1_000;

/// One roll does at most this much work: tables entered, weighted picks and drops (nested
/// tables that roll themselves many times would otherwise grow as rolls^depth).
pub const MAX_STEPS: u64 = 10_000;

/// A simulation stops after this much work in all (it runs under the world editor's lock).
pub const MAX_SIMULATION_STEPS: u64 = 20_000_000;

/// One thing a roll drops.
#[derive(Debug, Clone, PartialEq)]
pub enum Drop {
    Star,
    Heart,
    Potion,
    /// A part of a minifigure from here.
    Part(MinifigureSource),
    /// A minifigure bag.
    Bag(MinifigureSource),
    /// One of these chests (`item/...`).
    Chest(Vec<Ref>),
    /// This item (`item/...`).
    Item(Ref),
}

/// What a roll needs from its caller.
pub struct Roller<'a> {
    /// A loot table by id (`loot/...`).
    pub table: &'a dyn Fn(&str) -> Option<LootTable>,
    /// Whether an entry limited to these worlds (`when.worlds`) drops here.
    pub in_worlds: &'a dyn Fn(&[Ref]) -> bool,
    /// Extra chance in percent for entries raised by `orb_chance` (Resourceful).
    pub orb_bonus: u64,
    /// Random numbers (any distribution over u64).
    pub random: &'a mut dyn FnMut() -> u64,
    /// The roll's loot power level (the client's `gethashfromloot(table, power, ...)`).
    pub power: u32,
    /// How the power changes the roll (tunables `loot.power`).
    pub rules: &'a LootPower,
    /// Tables missing or nesting too deep.
    pub warnings: Vec<String>,
    /// Work done so far (tables entered, weighted picks and drops, over all rolls): see
    /// [`MAX_STEPS`].
    pub spent: u64,
}

impl Roller<'_> {
    /// True with probability `p` (0..1).
    pub fn chance_of(&mut self, p: f64) -> bool {
        ((self.random)() % 1_000_000) < (p * 1_000_000.0).round().max(0.0) as u64
    }

    /// A number in `r`.
    pub fn in_range(&mut self, r: Range) -> u32 {
        // in u64: [0, u32::MAX] has 2^32 values, which a u32 wraps to 0
        let span = u64::from(r.max) - u64::from(r.min.min(r.max)) + 1;
        r.min.min(r.max) + ((self.random)() % span) as u32
    }

    /// One of `items` (weight, value), by weight.
    pub fn pick_weighted<T: Copy>(&mut self, items: &[(u32, T)]) -> Option<T> {
        let total: u64 = items.iter().map(|&(w, _)| u64::from(w)).sum();
        if total == 0 {
            return None;
        }
        let mut r = (self.random)() % total;
        for &(w, v) in items {
            if r < u64::from(w) {
                return Some(v);
            }
            r -= u64::from(w);
        }
        None
    }

    /// Rolls table `id` into `out`: entries in order; those with a `chance` roll on their own,
    /// those without `chance` or `weight` always drop, and the weighted ones (`rolls` times, one
    /// each) where the first of them is listed.
    pub fn roll(&mut self, id: &str, out: &mut Vec<Drop>) {
        let limit = self.spent + MAX_STEPS;
        self.roll_at(id, 0, limit, out)
    }

    /// Counts one step of work; false (and a warning) once the roll's budget is spent.
    fn step(&mut self, limit: u64, id: &str) -> bool {
        if self.spent >= limit {
            if !self.warnings.iter().any(|w| w.starts_with("loot roll too large")) {
                self.warnings.push(format!("loot roll too large at {id}: stopped after {MAX_STEPS} steps"));
            }
            return false;
        }
        self.spent += 1;
        true
    }

    /// Whether `out` holds the most one roll drops (`MAX_DROPS`).
    fn full(&self, out: &[Drop]) -> bool {
        out.len() >= MAX_DROPS
    }

    fn roll_at(&mut self, id: &str, depth: u32, limit: u64, out: &mut Vec<Drop>) {
        if !self.step(limit, id) || self.full(out) {
            return;
        }
        let Some(table) = (self.table)(id) else {
            self.warnings.push(format!("no loot table {id}"));
            return;
        };
        if depth > MAX_DEPTH {
            self.warnings.push(format!("loot tables nest too deep at {id}"));
            return;
        }
        let (rules, power) = (self.rules, self.power);
        let applies = |e: &LootEntry, in_worlds: &dyn Fn(&[Ref]) -> bool| {
            // everyone is a member here; once_per_player isn't kept yet
            e.when.as_ref().is_none_or(|w| w.worlds.is_empty() || in_worlds(&w.worlds)) && rules.tier_allowed(e.power_tier, power)
        };
        let weighted: Vec<&LootEntry> = table.entries.iter().filter(|e| e.weight.is_some() && applies(e, self.in_worlds)).collect();
        let mut weighted_done = false;
        for e in &table.entries {
            if e.weight.is_some() {
                if !weighted_done {
                    weighted_done = true;
                    let choices: Vec<(u32, usize)> = weighted.iter().enumerate().map(|(i, e)| (e.weight.unwrap_or(0), i)).collect();
                    for _ in 0..table.rolls {
                        if !self.step(limit, id) || self.full(out) {
                            break;
                        }
                        if let Some(i) = self.pick_weighted(&choices) {
                            self.give(&weighted[i].drop, depth, limit, out);
                        }
                    }
                }
                continue;
            }
            if !applies(e, self.in_worlds) {
                continue;
            }
            let drops = match e.chance {
                None => true,
                Some(p) => {
                    let bonus = e.when.as_ref().and_then(|w| w.bonus_stat.as_deref()) == Some("orb_chance");
                    let extra = if bonus { self.orb_bonus as f64 / 100.0 } else { 0.0 };
                    let mut factor = 1.0;
                    if e.drop.minifig_parts.is_some() {
                        factor *= LootPower::factor(&rules.parts, power);
                    }
                    if e.drop.minifig_bags.is_some() {
                        factor *= LootPower::factor(&rules.bags, power);
                    }
                    self.chance_of(p.fraction() * factor + extra)
                }
            };
            if drops {
                self.give(&e.drop, depth, limit, out);
            }
        }
    }

    /// The drops of one loot bundle.
    fn give(&mut self, b: &LootBundle, depth: u32, limit: u64, out: &mut Vec<Drop>) {
        // never more than MAX_DROPS in all; each drop counts as work too
        let room = |out: &Vec<Drop>, n: u32| (n as usize).min(MAX_DROPS.saturating_sub(out.len()));
        let before = out.len();
        for (r, d) in [(b.stars, Drop::Star), (b.hearts, Drop::Heart), (b.potions, Drop::Potion)] {
            if let Some(r) = r {
                let mut n = self.in_range(r);
                if d == Drop::Star && n > 0 {
                    n = ((f64::from(n) * LootPower::factor(&self.rules.stars, self.power)).round() as u32).max(1);
                }
                out.extend(std::iter::repeat_n(d, room(out, n)));
            }
        }
        if let Some(d) = &b.minifig_parts {
            let n = self.in_range(d.count);
            out.extend(std::iter::repeat_n(Drop::Part(d.from.clone()), room(out, n)));
        }
        if let Some(d) = &b.minifig_bags {
            let n = self.in_range(d.count);
            out.extend(std::iter::repeat_n(Drop::Bag(d.from.clone()), room(out, n)));
        }
        if !b.chest.is_empty() {
            out.push(Drop::Chest(b.chest.clone()));
        }
        let n = room(out, b.items.len() as u32);
        out.extend(b.items.iter().take(n).cloned().map(Drop::Item));
        self.spent += (out.len() - before) as u64;
        if let Some(table) = &b.table {
            self.roll_at(table, depth + 1, limit, out);
        }
    }
}

/// How often a table drops one thing, over many rolls.
#[derive(Debug, Clone, Serialize)]
pub struct Rate {
    /// What it is: `stars`, `item/...`, `chest: item/a | item/b`, `minifigure part (the world's)` ...
    pub what: String,
    /// Share of rolls that drop at least one.
    pub chance: f64,
    /// How many per roll, on average.
    pub per_roll: f64,
}

#[derive(Debug, Clone, Serialize)]
pub struct Simulation {
    pub rolls: u32,
    pub rates: Vec<Rate>,
    /// Share of rolls that drop nothing.
    pub nothing: f64,
    pub warnings: Vec<String>,
}

fn label(d: &Drop) -> String {
    let from = |f: &MinifigureSource| match f {
        MinifigureSource::World(_) => "the world's".to_string(),
        MinifigureSource::Some(list) => list.join(" | "),
    };
    match d {
        Drop::Star => "stars".into(),
        Drop::Heart => "health orbs".into(),
        Drop::Potion => "potions".into(),
        Drop::Part(f) => format!("minifigure part ({})", from(f)),
        Drop::Bag(f) => format!("minifigure bag ({})", from(f)),
        Drop::Chest(list) => format!("chest: {}", list.join(" | ")),
        Drop::Item(i) => i.clone(),
    }
}

/// Rolls table `id` `rolls` times at loot power `power` and counts what drops (with a fixed
/// seed: the same table gives the same rates).
pub fn simulate(table: &dyn Fn(&str) -> Option<LootTable>, in_worlds: &dyn Fn(&[Ref]) -> bool, id: &str, rolls: u32, power: u32, rules: &LootPower) -> Simulation {
    let mut state: u64 = 0x9e37_79b9_7f4a_7c15;
    let mut random = move || {
        // xorshift64*, as the server's
        state ^= state >> 12;
        state ^= state << 25;
        state ^= state >> 27;
        state.wrapping_mul(0x2545_f491_4f6c_dd1d)
    };
    let mut r = Roller { table, in_worlds, orb_bonus: 0, random: &mut random, power, rules, warnings: Vec::new(), spent: 0 };
    let mut counts: BTreeMap<String, (u64, u32)> = BTreeMap::new();
    let mut empty = 0;
    let asked = rolls;
    let mut rolls = 0;
    for _ in 0..asked {
        if r.spent >= MAX_SIMULATION_STEPS {
            r.warnings.push(format!("simulation stopped after {rolls} of {asked} rolls (too much work)"));
            break;
        }
        rolls += 1;
        let mut out = Vec::new();
        r.roll(id, &mut out);
        if out.is_empty() {
            empty += 1;
        }
        let mut this: BTreeMap<String, u64> = BTreeMap::new();
        for d in &out {
            *this.entry(label(d)).or_default() += 1;
        }
        for (what, n) in this {
            let c = counts.entry(what).or_default();
            c.0 += n;
            c.1 += 1;
        }
    }
    let mut warnings = r.warnings;
    warnings.sort();
    warnings.dedup();
    let n = rolls.max(1) as f64;
    let mut rates: Vec<Rate> = counts.into_iter().map(|(what, (total, rolls_with))| Rate { what, chance: rolls_with as f64 / n, per_roll: total as f64 / n }).collect();
    rates.sort_by(|a, b| b.chance.total_cmp(&a.chance).then_with(|| a.what.cmp(&b.what)));
    Simulation { rolls, rates, nothing: empty as f64 / n, warnings }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn tables(list: &[serde_json::Value]) -> BTreeMap<String, LootTable> {
        list.iter().map(|v| (v["id"].as_str().unwrap().to_string(), serde_json::from_value(v.clone()).unwrap())).collect()
    }

    #[test]
    fn huge_tables_are_bounded() {
        let t = tables(&[
            json!({ "id": "loot/many", "entries": [{ "drop": { "hearts": 4_000_000_000u32, "stars": [0, 4_294_967_295u32] } }] }),
            json!({ "id": "loot/full", "entries": [{ "drop": { "hearts": [0, 4_294_967_295u32] } }] }),
            json!({ "id": "loot/rolls", "rolls": 4_000_000_000u32, "entries": [{ "weight": 1, "drop": {} }] }),
            json!({ "id": "loot/fan", "rolls": 50, "entries": [{ "weight": 1, "drop": { "table": "loot/fan" } }] }),
        ]);
        let table = |id: &str| t.get(id).cloned();
        let rules = LootPower::default();
        for id in ["loot/many", "loot/full", "loot/rolls", "loot/fan"] {
            let start = std::time::Instant::now();
            let sim = simulate(&table, &|_| true, id, 200_000, 1000, &rules);
            assert!(start.elapsed() < std::time::Duration::from_secs(20), "{id} took {:?}", start.elapsed());
            assert!(sim.rates.iter().all(|r| r.per_roll <= MAX_DROPS as f64), "{id}");
        }
        // a [0, u32::MAX] range no longer divides by zero
        let mut zero = || 0u64;
        let mut r = Roller { table: &table, in_worlds: &|_| true, orb_bonus: 0, random: &mut zero, power: 1000, rules: &rules, warnings: Vec::new(), spent: 0 };
        assert_eq!(r.in_range(Range { min: 0, max: u32::MAX }), 0);
        let mut out = Vec::new();
        r.roll("loot/many", &mut out);
        assert_eq!(out.len(), MAX_DROPS);
        let mut out = Vec::new();
        r.roll("loot/fan", &mut out);
        assert!(r.warnings.iter().any(|w| w.starts_with("loot roll too large")), "{:?}", r.warnings);
    }

    #[test]
    fn rates_follow_the_rules() {
        let tables: BTreeMap<String, LootTable> = [
            (
                "loot/a",
                json!({ "id": "loot/a", "rolls": 1, "entries": [
                    { "drop": { "stars": [2, 4] } },
                    { "chance": "25%", "drop": { "items": ["item/x"] } },
                    { "weight": 3, "drop": { "potions": 1 } },
                    { "weight": 1, "drop": { "table": "loot/b" } },
                    { "chance": "100%", "when": { "worlds": ["world/elsewhere"] }, "drop": { "hearts": 1 } }
                ] }),
            ),
            ("loot/b", json!({ "id": "loot/b", "entries": [{ "drop": { "chest": ["item/c1", "item/c2"] } }] })),
        ]
        .into_iter()
        .map(|(k, v)| (k.to_string(), serde_json::from_value(v).unwrap()))
        .collect();
        let rules = LootPower::default();
        let s = simulate(&|id| tables.get(id).cloned(), &|_| false, "loot/a", 20_000, 1000, &rules);
        let rate = |w: &str| s.rates.iter().find(|r| r.what == w).map_or((0.0, 0.0), |r| (r.chance, r.per_roll));
        assert_eq!(rate("stars").0, 1.0);
        assert!((rate("stars").1 - 3.0).abs() < 0.05, "{:?}", rate("stars"));
        assert!((rate("item/x").0 - 0.25).abs() < 0.02);
        assert!((rate("potions").0 - 0.75).abs() < 0.02);
        assert!((rate("chest: item/c1 | item/c2").0 - 0.25).abs() < 0.02);
        assert_eq!(rate("health orbs").0, 0.0, "only in world/elsewhere");
        assert_eq!(s.nothing, 0.0);
        assert!(simulate(&|id| tables.get(id).cloned(), &|_| true, "loot/missing", 10, 0, &rules).warnings[0].contains("no loot table"));
    }

    #[test]
    fn power_scales_the_roll() {
        let tables: BTreeMap<String, LootTable> = [(
            "loot/p",
            json!({ "id": "loot/p", "entries": [
                { "drop": { "stars": 10 } },
                { "chance": "50%", "drop": { "minifig_parts": { "from": "world", "count": 1 } } },
                { "power_tier": 4000, "drop": { "items": ["item/chest"] } }
            ] }),
        )]
        .into_iter()
        .map(|(k, v)| (k.to_string(), serde_json::from_value(v).unwrap()))
        .collect();
        let rate = |s: &Simulation, w: &str| s.rates.iter().find(|r| r.what.starts_with(w)).map_or((0.0, 0.0), |r| (r.chance, r.per_roll));
        // no rules: power changes nothing
        let flat = LootPower::default();
        let s = simulate(&|id| tables.get(id).cloned(), &|_| false, "loot/p", 4000, 100, &flat);
        assert_eq!(rate(&s, "stars").1, 10.0);
        assert_eq!(rate(&s, "item/chest").0, 1.0);
        // a curve: 1x at 1000, 2x at 3000 (1.5x at 2000); parts half as likely at 0; tiers above power + 1000 skipped
        let rules = LootPower { stars: vec![[1000.0, 1.0], [3000.0, 2.0]], parts: vec![[0.0, 0.5], [1000.0, 1.0]], bags: vec![], tier_window: Some(1000) };
        assert_eq!(LootPower::factor(&rules.stars, 0), 1.0);
        assert_eq!(LootPower::factor(&rules.stars, 2000), 1.5);
        assert_eq!(LootPower::factor(&rules.stars, 9000), 2.0);
        let s = simulate(&|id| tables.get(id).cloned(), &|_| false, "loot/p", 4000, 2000, &rules);
        assert_eq!(rate(&s, "stars").1, 15.0);
        assert!((rate(&s, "minifigure part").0 - 0.5).abs() < 0.03);
        let s = simulate(&|id| tables.get(id).cloned(), &|_| false, "loot/p", 4000, 0, &rules);
        assert!((rate(&s, "minifigure part").0 - 0.25).abs() < 0.03);
        assert_eq!(rate(&s, "item/chest").0, 0.0, "tier 4000 above 0 + 1000");
    }
}
