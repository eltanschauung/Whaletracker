//! Coalesced invalidations run on every sink instance. Only the configured owner
//! rebuilds, and MySQL serializes rebuilds even when two hosts claim that role.
use crate::{
    config::{
        now_secs, number, Config, RANK_MAX_MATCHES, RANK_MIN_KILLS_ASSISTS, RANK_MIN_MATCHES,
        RANK_MIN_MATCH_DURATION,
    },
    database::{connection, with_named_lock},
};
use mysql::{params, prelude::Queryable, Pool, PooledConn};
use std::{
    sync::{
        atomic::{AtomicU8, Ordering},
        Arc,
    },
    thread,
    time::{Duration, Instant},
};

const WHALE_POINTS_SQL_EXPR: &str = r#"ROUND(
    1000.0
    * SQRT(GREATEST(a.kills + a.deaths, 1) / (GREATEST(a.kills + a.deaths, 1) + 400.0))
    * (
        5.0 * ((a.kills + (a.assists * 0.35)) / (a.deaths + 20.0))
        + LN(1.0 + (a.damage / (150.0 * GREATEST(a.kills + a.deaths, 1))))
        + 0.60 * LN(1.0 + (a.healing / (100.0 * GREATEST(a.kills + a.deaths, 1))))
        + 0.90 * LN(1.0 + ((60.0 * a.total_ubers) / GREATEST(a.kills + a.deaths, 1)))
    )
)"#;

// Grouped by game mode prefix, then alphabetically within each group.
const RANKED_MAPS: &[&str] = &[
    "2koth_abbey",
    "cp_badlands",
    "cp_bantlands_b3",
    "cp_coldfront",
    "cp_dustbowl_pro_b1",
    "cp_dustbowl_winter",
    "cp_granary",
    "cp_gravelpit",
    "cp_gullywash_final1",
    "cp_holyhell",
    "cp_mercenarypark",
    "cp_metalworks",
    "cp_mossrock",
    "cp_nagae_b3",
    "cp_powerhouse_no_timer",
    "cp_snakewater_final1",
    "cp_steel_trad",
    "cp_sunshine",
    "cp_sunshine_event",
    "ctf_doublecross_snowy",
    "ctf_frosty",
    "ctf_turbine",
    "ctf_turbine_festive",
    "ctf_well",
    "dm_congo_b1",
    "garbage_day",
    "koth_aquaticruin_final2",
    "koth_bagel_rc11",
    "koth_bagel_rc13",
    "koth_brawl_rc1",
    "koth_brine_rc3a",
    "koth_candidfriend",
    "koth_cascade",
    "koth_citadel_a7",
    "koth_dolls_playground_a6",
    "koth_dusker",
    "koth_eientei_final1",
    "koth_eivent_final",
    "koth_factory",
    "koth_genbu_ravine_b1",
    "koth_genbu_ravine_v1",
    "koth_govan_rc2",
    "koth_harvest_event",
    "koth_harvest_final",
    "koth_harvest_winter_v3",
    "koth_highpass",
    "koth_icetower_rc7",
    "koth_kemptown_rc4",
    "koth_king",
    "koth_lakeside_final",
    "koth_lumberyard_pro",
    "koth_manjuu_final",
    "koth_minnesota_a2",
    "koth_namicott_j",
    "koth_nerve",
    "koth_nucleus",
    "koth_offblast_pro",
    "koth_product_final",
    "koth_product_pro",
    "koth_rocktop_rc2",
    "koth_sharkbay",
    "koth_slaughterhouse_72_rc1",
    "koth_soot_final1",
    "koth_suijin",
    "koth_sunnymilk",
    "koth_touhvest_b6",
    "koth_touhvest_event_b1",
    "koth_watermill_final",
    "pl_badwater",
    "pl_badwater_snowy2",
    "pl_bantwater2_a1",
    "pl_barnblitz",
    "pl_borneo",
    "pl_frontier_final",
    "pl_pier",
    "pl_silverline_rc12",
    "pl_snowycoast",
    "pl_swiftwater_final1",
    "pl_upward",
    "pl_vigil_rc10",
    "plr_bananabay",
    "plr_hightower",
    "plr_hightower_event",
];

pub struct PointsCache {
    pool: Pool,
    cfg: Config,
    pending: AtomicU8,
    max_wait: Duration,
    map_debounce: Duration,
}

const CLEAN: u8 = 0;
const ROUND: u8 = 1;
const FINALIZE: u8 = 2;

type CacheState = (u8, u64, u64, u64, u64);

fn read_state(conn: &mut PooledConn) -> Result<Option<(CacheState, bool)>, String> {
    conn.query_first(
        "SELECT dirty, dirty_updated_at, dirty_generation, dirty_since, \
         CAST(UNIX_TIMESTAMP(CURRENT_TIMESTAMP(3))*1000 AS UNSIGNED), \
         COALESCE(last_reason = 'match_finalize', 0) \
         FROM whaletracker_points_cache_state WHERE cache_key = 'global' LIMIT 1"
    ).map(|row| row.map(|(dirty, updated, generation, since, now, finalized)|
        ((dirty, updated, generation, since, now), finalized))).map_err(|err| err.to_string())
}

fn due(state: Option<(CacheState, bool)>, round_ms: u64, map_ms: u64, max_wait_ms: u64) -> Option<u64> {
    let (state, finalized) = state?;
    let delay = if finalized { map_ms.max(round_ms) } else { round_ms };
    eligible_generation(Some(state), delay, max_wait_ms)
}

fn eligible_generation(state: Option<CacheState>, debounce_ms: u64, max_wait_ms: u64) -> Option<u64> {
    let (dirty, updated, generation, since, now) = state?;
    if dirty == 0 || (now.saturating_sub(updated) < debounce_ms
        && now.saturating_sub(if since == 0 { updated } else { since }) < max_wait_ms)
    {
        return None;
    }
    Some(generation)
}

impl PointsCache {
    pub fn new(pool: Pool, cfg: Config) -> Arc<Self> {
        Arc::new(Self {
            pool,
            cfg,
            pending: AtomicU8::new(ROUND),
            map_debounce: Duration::from_millis(
                number("WT_POINTS_CACHE_MAP_DEBOUNCE_MS", 12_000).clamp(1, 3_600_000),
            ),
            max_wait: Duration::from_millis(
                number("WT_POINTS_CACHE_MAX_WAIT_MS", 30_000).clamp(1, 3_600_000),
            ),
        })
    }

    pub fn mark_dirty(&self, finalized: bool) {
        // A coalesced round marker must not shorten the map-change grace period.
        self.pending.fetch_max(if finalized { FINALIZE } else { ROUND }, Ordering::Release);
    }

    pub fn worker_loop(self: Arc<Self>) {
        let mut last_touch: Option<Instant> = None;
        loop {
            if last_touch.is_none_or(|last| last.elapsed() >= self.cfg.cache_touch)
                && self.pending.load(Ordering::Acquire) != CLEAN
            {
                let reason = self.pending.swap(CLEAN, Ordering::AcqRel);
                match self.persist_invalidation(reason) {
                    Ok(()) => last_touch = Some(Instant::now()),
                    Err(err) => {
                        self.pending.fetch_max(reason, Ordering::Release);
                        eprintln!("[points-cache] invalidation retained after error: {err}");
                    }
                }
            }
            if self.cfg.bind_port() == self.cfg.cache_owner_port {
                if let Err(err) = self.poll_and_rebuild() {
                    eprintln!("[points-cache] rebuild deferred: {err}");
                }
            }
            thread::sleep(self.cfg.cache_poll);
        }
    }

    fn persist_invalidation(&self, reason: u8) -> Result<(), String> {
        let mut conn = connection(&self.pool)?;
        // Both listeners invalidate the same table but only the owner rebuilds.
        conn.exec_drop(
            "INSERT INTO whaletracker_points_cache_state \
             (cache_key, dirty, dirty_updated_at, last_reason, last_rebuilt_at, dirty_generation, dirty_since) \
             VALUES ('global', 1, CAST(UNIX_TIMESTAMP(CURRENT_TIMESTAMP(3))*1000 AS UNSIGNED), ?, 0, 1, CAST(UNIX_TIMESTAMP(CURRENT_TIMESTAMP(3))*1000 AS UNSIGNED)) \
             ON DUPLICATE KEY UPDATE \
             last_reason = IF(dirty = 1 AND last_reason = 'match_finalize', last_reason, VALUES(last_reason)), \
             dirty_since = CASE WHEN dirty = 0 OR dirty_since = 0 THEN VALUES(dirty_updated_at) ELSE dirty_since END, \
             dirty = 1, dirty_updated_at = VALUES(dirty_updated_at), \
             dirty_generation = dirty_generation + 1",
            (if reason == FINALIZE { "match_finalize" } else { "round_end" },),
        ).map_err(|err| err.to_string())
    }

    fn poll_and_rebuild(&self) -> Result<(), String> {
        let mut conn = connection(&self.pool)?;
        let debounce_ms = self.cfg.cache_debounce.as_millis() as u64;
        let map_ms = self.map_debounce.as_millis() as u64;
        let max_wait_ms = self.max_wait.as_millis() as u64;
        // A hint only: never retain a negative result beyond this poll.
        if due(read_state(&mut conn)?, debounce_ms, map_ms, max_wait_ms).is_none() {
            return Ok(());
        }
        with_named_lock(conn, "wt-points-cache", 0, |conn| {
            // Every decision field, including database time, must be read again
            // after locking: another owner or writer may have changed the state.
            let Some(generation) = due(read_state(conn)?, debounce_ms, map_ms, max_wait_ms)
                else { return Ok(()); };

            self.rebuild(conn)?;
            // A later invalidation has a different generation even if it happened
            // in the same millisecond. Never acknowledge the newer writer's work.
            conn.exec_drop(
                "UPDATE whaletracker_points_cache_state SET dirty = 0, dirty_since = 0, \
                 last_rebuilt_at = CAST(UNIX_TIMESTAMP(CURRENT_TIMESTAMP(3))*1000 AS UNSIGNED), last_reason = 'rebuilt' \
                 WHERE cache_key = 'global' AND dirty = 1 AND dirty_generation = :generation",
                params! { "generation" => generation },
            ).map_err(|err| err.to_string())?;
            Ok(())
        }).map(|_| ())
    }

    fn rebuild(&self, conn: &mut PooledConn) -> Result<(), String> {
        conn.query_drop("CREATE TABLE IF NOT EXISTS whaletracker_points_cache_build LIKE whaletracker_points_cache")
            .map_err(|err| err.to_string())?;
        conn.query_drop("TRUNCATE TABLE whaletracker_points_cache_build")
            .map_err(|err| err.to_string())?;
        let insert_sql = build_insert_sql(now_secs());
        conn.query_drop(insert_sql).map_err(|err| err.to_string())?;
        // Atomic publication: readers never observe an empty or half-built cache.
        conn.query_drop(
            "RENAME TABLE whaletracker_points_cache TO whaletracker_points_cache_swap, \
             whaletracker_points_cache_build TO whaletracker_points_cache, \
             whaletracker_points_cache_swap TO whaletracker_points_cache_build",
        )
        .map_err(|err| err.to_string())
    }
}

fn build_insert_sql(now: u64) -> String {
    let maps = RANKED_MAPS
        .iter()
        .map(|map| format!("'{map}'"))
        .collect::<Vec<_>>()
        .join(", ");

    // MariaDB expands each reference to scored into a separate history scan.
    // Keep both eligibility groups in one window, and materialize the small
    // color table in the target collation so the final join can use a key.
    format!(
        "INSERT INTO whaletracker_points_cache_build \
         (steamid, points, rank, name_color, updated_at, matches_used, rolling_kills, rolling_deaths, window_started_at, window_ended_at) \
         WITH recent_matches AS (\
             SELECT lp.steamid, \
                    GREATEST(COALESCE(lp.kills, 0), 0) AS kills, \
                    GREATEST(COALESCE(lp.deaths, 0), 0) AS deaths, \
                    GREATEST(COALESCE(lp.assists, 0), 0) AS assists, \
                    GREATEST(COALESCE(lp.damage, 0), 0) AS damage, \
                    GREATEST(COALESCE(lp.healing, 0), 0) AS healing, \
                    GREATEST(COALESCE(lp.total_ubers, 0), 0) AS total_ubers, \
                    l.started_at, l.ended_at, \
                    ROW_NUMBER() OVER (\
                        PARTITION BY lp.steamid \
                        ORDER BY l.ended_at DESC, l.log_id DESC\
                    ) AS recent_row \
             FROM whaletracker_log_players lp \
             INNER JOIN whaletracker_logs l ON l.log_id = lp.log_id \
             WHERE (l.finalized = 1 OR l.points_snapshot_at > 0) \
               AND l.ended_at > 0 \
               AND l.duration > {min_duration} \
               AND (GREATEST(COALESCE(lp.kills, 0), 0) \
                    + GREATEST(COALESCE(lp.assists, 0), 0)) > {min_kills_assists} \
               AND LOWER(SUBSTRING_INDEX(SUBSTRING_INDEX(l.map, '/', -1), '.ugc', 1)) IN ({maps})\
         ), aggregates AS (\
             SELECT steamid, COUNT(*) AS matches_used, \
                    MIN(started_at) AS window_started_at, \
                    MAX(ended_at) AS window_ended_at, \
                    SUM(kills) AS kills, SUM(deaths) AS deaths, \
                    SUM(assists) AS assists, SUM(damage) AS damage, \
                    SUM(healing) AS healing, SUM(total_ubers) AS total_ubers \
             FROM recent_matches \
             WHERE recent_row <= {max_matches} \
             GROUP BY steamid\
         ), scored AS (\
             SELECT a.*, CASE WHEN a.matches_used >= {min_matches} \
                             THEN {expr} ELSE 0 END AS points \
             FROM aggregates a\
         ), ranked AS (\
             SELECT scored.*, CASE WHEN matches_used >= {min_matches} THEN \
                    ROW_NUMBER() OVER (PARTITION BY (matches_used >= {min_matches}) \
                                       ORDER BY points DESC, steamid ASC) ELSE 0 END AS rank \
             FROM scored\
         ) \
         SELECT w.steamid, COALESCE(s.points, 0), COALESCE(s.rank, 0), \
                COALESCE(NULLIF(f.color COLLATE utf8mb4_uca1400_ai_ci, ''), \
                         COALESCE(NULLIF(c.name_color, ''), 'gold')), \
                {now}, COALESCE(s.matches_used, 0), \
                COALESCE(s.kills, 0), COALESCE(s.deaths, 0), \
                COALESCE(s.window_started_at, 0), COALESCE(s.window_ended_at, 0) \
         FROM whaletracker w \
         LEFT JOIN ranked s ON s.steamid = w.steamid \
         LEFT JOIN (SELECT DISTINCT steamid COLLATE utf8mb4_uca1400_ai_ci AS steamid, color \
                    FROM filters_namecolors) f ON f.steamid = w.steamid \
         LEFT JOIN whaletracker_points_cache c ON c.steamid = w.steamid",
        min_duration = RANK_MIN_MATCH_DURATION,
        min_kills_assists = RANK_MIN_KILLS_ASSISTS,
        max_matches = RANK_MAX_MATCHES,
        min_matches = RANK_MIN_MATCHES,
        expr = WHALE_POINTS_SQL_EXPR,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    #[test]
    fn only_map_finalization_gets_extra_grace_and_max_wait_still_wins() {
        let check = |is_map, now, since| due(Some(((1, 10_000, 7, since, now), is_map)), 3000, 12_000, 30_000);
        assert_eq!(check(false, 13_000, 10_000), Some(7));
        assert_eq!(check(true, 21_999, 10_000), None);
        assert_eq!(check(true, 22_000, 10_000), Some(7));
        assert_eq!(due(Some(((1, 30_999, 8, 1000, 31_000), true)), 3000, 12_000, 30_000), Some(8));
    }

    #[test]
    fn eligibility_boundaries_preserve_debounce_and_max_wait() {
        assert_eq!(eligible_generation(None, 3000, 30_000), None);
        assert_eq!(eligible_generation(Some((0, 0, 1, 0, 90_000)), 3000, 30_000), None);
        assert_eq!(eligible_generation(Some((1, 1000, 7, 0, 3999)), 3000, 30_000), None);
        assert_eq!(eligible_generation(Some((1, 1000, 7, 0, 4000)), 3000, 30_000), Some(7));
        assert_eq!(eligible_generation(Some((1, 30_999, 8, 1000, 31_000)), 3000, 30_000), Some(8));
        assert_eq!(eligible_generation(Some((1, 5000, 8, 5000, 4000)), 3000, 30_000), None);
    }

    // Deterministic interleaving/query-count MODEL, using the production
    // eligibility function. Does not execute MariaDB or the pool/lock wrapper.
    fn model_poll(probe: Option<CacheState>, locked: Option<CacheState>, lock_available: bool,
        invalidate_during_build: bool) -> (usize, usize, bool)
    {
        let mut queries = 1; // unlocked probe
        if eligible_generation(probe, 3000, 30_000).is_none() {
            return (queries, 0, false);
        }
        queries += 1; // GET_LOCK
        if !lock_available { return (queries, 0, false); }
        queries += 2; // locked reread + RELEASE_LOCK, also on early return
        let Some(generation) = eligible_generation(locked, 3000, 30_000) else {
            return (queries, 0, false);
        };
        queries += 5; // four existing rebuild statements + guarded UPDATE
        let current_generation = generation + u64::from(invalidate_during_build);
        (queries, 1, current_generation == generation)
    }

    #[test]
    fn poll_query_count_model() {
        let clean = Some((0, 1000, 1, 0, 5000));
        let waiting = Some((1, 4000, 2, 4000, 5000));
        let due = Some((1, 1000, 3, 1000, 5000));
        assert_eq!(model_poll(None, None, true, false), (1, 0, false));
        assert_eq!(model_poll(clean, clean, true, false), (1, 0, false));
        assert_eq!(model_poll(waiting, waiting, true, false), (1, 0, false));
        assert_eq!(model_poll(due, due, true, false), (9, 1, true));
        assert_eq!(model_poll(due, due, false, false), (2, 0, false));
        println!("poll statement-count model: clean/debouncing/missing 3 -> 1; due rebuild 8 -> 9; lock contention 1 -> 2");
    }

    #[test]
    fn poll_interleaving_model_rereads_all_decisions() {
        let due = Some((1, 1000, 3, 1000, 5000));
        // Another owner finished after our probe; no second rebuild.
        assert_eq!(model_poll(due, Some((0, 1000, 3, 0, 5000)), true, false), (4, 0, false));
        // A writer renewed debounce before acquisition; do not rebuild early.
        assert_eq!(model_poll(due, Some((1, 4999, 4, 1000, 5000)), true, false), (4, 0, false));
        // New generation is used if still due, never the probe generation.
        assert_eq!(model_poll(due, Some((1, 1000, 4, 1000, 5000)), true, false), (9, 1, true));
        // A writer invalidating during rebuild prevents clearing dirty.
        assert_eq!(model_poll(due, due, true, true), (9, 1, false));
        // A negative hint is not retained: the next poll observes the writer.
        assert_eq!(model_poll(Some((0, 0, 2, 0, 5000)), due, true, false), (1, 0, false));
        assert_eq!(model_poll(due, due, true, false), (9, 1, true));
    }

    #[test]
    fn ranked_maps_are_grouped_sorted_and_unique() {
        let mut previous = ("", "");
        let mut seen = HashSet::new();
        for map in RANKED_MAPS {
            let mode = map.split_once('_').map_or(*map, |(mode, _)| mode);
            let current = (mode, *map);
            assert!(current >= previous, "{map} is out of order");
            assert!(seen.insert(*map), "{map} is duplicated");
            previous = current;
        }
    }

    #[test]
    fn rolling_query_has_required_boundaries() {
        let sql = build_insert_sql(123);
        assert!(sql.contains("l.duration > 300"));
        assert!(sql.contains("(l.finalized = 1 OR l.points_snapshot_at > 0)"));
        assert!(sql.contains("recent_row <= 100"));
        assert!(sql.contains("CASE WHEN a.matches_used >= 35"));
        assert!(sql.contains("matches_used >= 35"));
        assert!(sql.contains("ORDER BY l.ended_at DESC, l.log_id DESC"));
        assert!(sql.contains("SUBSTRING_INDEX(SUBSTRING_INDEX(l.map, '/', -1), '.ugc', 1)"));
        assert!(!sql.contains("playtime"));
    }
}
