//! Previews (docs/SERVER-ARCHITECTURE.md "Content versions and previews"): a world editor plays a
//! world as the editor's working copy has it now (its unpublished changes too), with gameplay on
//! (enemies move and fight, loot drops, trigger walls and scripts run), in a copy of their own.
//! The working copy's spawns, trigger walls, scripts and jump pads replace the published ones
//! there; definitions (templates, skills, loot tables) stay the published content's. The copy
//! is dropped once it has been empty a while (worlds.rs).

use std::{
    collections::{HashMap, HashSet},
    sync::{Arc, LazyLock, Mutex},
    time::{Duration, Instant},
};

use lmoxide_content::views;
use lmoxide_net::types::Id32;
use lmoxide_survey::TriggerWall;
use tracing::{info, warn};

use crate::{
    instance::{Mode, Pf},
    npc::SpawnDef,
};

/// What a preview copy runs instead of the published content.
pub struct Preview {
    /// Who asked for it.
    pub owner: Id32,
    pub residents: Vec<SpawnDef>,
    pub walls: Vec<TriggerWall>,
    pub scripts: Option<crate::scripts::Playfield>,
}

static PREVIEWS: LazyLock<Mutex<HashMap<Pf, Arc<Preview>>>> = LazyLock::new(Default::default);
static THROTTLE: LazyLock<Mutex<Throttle>> = LazyLock::new(Default::default);

/// Time between one owner's previews. Each loads the whole working copy and reserves a copy of
/// the world until it has been empty a while.
const COOLDOWN: Duration = Duration::from_secs(30);
/// Preview copies (made or being made) one owner has at a time.
const MAX_PER_OWNER: usize = 2;
/// Preview copies (made or being made) on the server at a time.
const MAX_PER_SERVER: usize = 8;

/// Previews being made, and when each owner last asked for one.
#[derive(Default)]
struct Throttle {
    making: HashSet<Id32>,
    last: HashMap<Id32, Instant>,
}

impl Throttle {
    /// Lets `owner` make a preview at `now` (and marks it being made), given the preview
    /// copies that exist (`live`: all of them, `own`: the owner's), or says why not.
    fn admit(&mut self, owner: Id32, now: Instant, live: usize, own: usize) -> Result<(), String> {
        self.last.retain(|_, t| now.saturating_duration_since(*t) < COOLDOWN);
        if self.making.contains(&owner) {
            return Err("your last preview is still being made".into());
        }
        if let Some(t) = self.last.get(&owner) {
            let wait = COOLDOWN.saturating_sub(now.saturating_duration_since(*t));
            return Err(format!("wait {} s before the next preview", wait.as_secs().max(1)));
        }
        if own >= MAX_PER_OWNER {
            return Err(format!("you already have {own} previews (empty ones are dropped after a while)"));
        }
        if live + self.making.len() >= MAX_PER_SERVER {
            return Err("this server has as many previews as it allows; try again later".into());
        }
        self.making.insert(owner);
        self.last.insert(owner, now);
        Ok(())
    }

    fn done(&mut self, owner: Id32) {
        self.making.remove(&owner);
    }
}

/// Clears an owner's preview from `Throttle::making` once it is made (or failed).
struct Making(Id32);

impl Drop for Making {
    fn drop(&mut self) {
        THROTTLE.lock().unwrap().done(self.0);
    }
}

/// The preview copy `pf` is, if it is one.
pub fn of(pf: Pf) -> Option<Arc<Preview>> {
    PREVIEWS.lock().unwrap().get(&pf).cloned()
}

/// A new preview copy of playfield `model` for `owner`, from the working copy as it is now, and
/// how many errors the working copy has (what has one is left out). Slow (it loads the working
/// copy): not on a game connection's task.
pub fn start(owner: Id32, model: u32) -> Result<(Pf, usize), String> {
    let (live, own) = {
        let previews = PREVIEWS.lock().unwrap();
        (previews.len(), previews.values().filter(|p| p.owner == owner).count())
    };
    THROTTLE.lock().unwrap().admit(owner, Instant::now(), live, own)?;
    let _making = Making(owner);
    let dir = crate::editor::work(|w| w.dir().to_path_buf()).ok_or("this server has no world editor working copy")?;
    let (content, errors) = crate::gamedata::load_version(&dir);
    for e in errors.iter().take(5) {
        warn!(?owner, "preview: the working copy: {e}");
    }
    let residents: Vec<SpawnDef> =
        crate::npc::resident_list(crate::spawns::table_of(&content)).into_iter().filter(|(pf, _)| *pf == model).map(|(_, d)| d).collect();
    let (walls, scripts) = crate::editor::work(|work| {
        let walls = views::walls_of(work, model);
        let notes = views::notes_of(work, model);
        let spawns = crate::survey::wave_spawns(work, model);
        let scripts = (!notes.scripts.is_empty() || !spawns.is_empty())
            .then(|| crate::scripts::Playfield { scripts: notes.scripts, notes: notes.notes, spawns });
        (walls, scripts)
    })
    .unwrap_or_default();
    // gameplay on: the maxed mode's rules
    let pf = crate::instance::new_copy(model, Mode::Maxed).ok_or("every copy of that world is in use")?;
    info!(?owner, playfield = ?pf, residents = residents.len(), walls = walls.len(), scripts = scripts.is_some(), errors = errors.len(), "preview made");
    PREVIEWS.lock().unwrap().insert(pf, Arc::new(Preview { owner, residents, walls, scripts }));
    Ok((pf, errors.len()))
}

/// Forgets preview copy `pf` (dropped, worlds.rs).
pub fn end(pf: Pf) {
    PREVIEWS.lock().unwrap().remove(&pf);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn previews_are_throttled() {
        let (a, b) = (Id32::new(1, 1), Id32::new(1, 2));
        let mut t = Throttle::default();
        let t0 = Instant::now();
        t.admit(a, t0, 0, 0).unwrap();
        // one at a time per owner, then a cooldown
        assert!(t.admit(a, t0, 0, 0).unwrap_err().contains("still being made"));
        t.done(a);
        assert!(t.admit(a, t0 + Duration::from_secs(1), 1, 1).unwrap_err().contains("wait"));
        t.admit(a, t0 + COOLDOWN, 1, 1).unwrap();
        t.done(a);
        // at most MAX_PER_OWNER copies each
        assert!(t.admit(a, t0 + COOLDOWN * 2, 2, MAX_PER_OWNER).unwrap_err().contains("already have"));
        // and MAX_PER_SERVER on the server, those being made included
        assert!(t.admit(b, t0, MAX_PER_SERVER, 0).is_err());
        t.admit(a, t0 + COOLDOWN * 3, 0, 0).unwrap();
        assert!(t.admit(b, t0, MAX_PER_SERVER - 1, 0).is_err(), "a's preview being made counts");
        t.done(a);
        t.admit(b, t0, MAX_PER_SERVER - 1, 0).unwrap();
    }
}
