//! Energy figures the vehicle itself reports for a completed charge session.
//!
//! Parallax's `charge_session_breakdown` carries the vehicle's running totals
//! for the current session: energy into the pack, and the total taken from the
//! charger (pack plus vehicle systems, climate and outlets). They are the
//! figures on the vehicle's "Last charge session" card. The detector's
//! estimate, battery-level delta times usable capacity, reads several percent
//! low against them (a 37% to 70% home session: 40.3 kWh estimated, 44.2 kWh
//! into the pack and 46.2 kWh in total on the vehicle), so the vehicle's own
//! figures replace the estimate whenever they were recorded.
//!
//! Sessions with a Rivian charge-history record keep the energy Rivian billed.

use anyhow::Result;
use chrono::{DateTime, Duration, Utc};
use sqlx::PgPool;
use uuid::Uuid;

/// Breakdown frames this long after the session end still carry its final
/// totals; a longer look could reach the next session's reset counters.
const END_LOOKAHEAD_SECONDS: i64 = 300;
/// The battery-level estimate is checked against the vehicle's figure only
/// when it is this large; below it, whole-percent steps dominate.
const MIN_ESTIMATE_FOR_CHECK_WH: f64 = 5_000.0;
/// A vehicle figure this far from the battery-level estimate belongs to some
/// other session (a stale counter), not to this one.
const MIN_RATIO_TO_ESTIMATE: f64 = 0.75;
const MAX_RATIO_TO_ESTIMATE: f64 = 1.5;

/// The last breakdown totals recorded for a session, in kWh.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct BreakdownTotals {
    pub pack_kwh: Option<f64>,
    pub total_kwh: Option<f64>,
}

/// Energy to store on the session, in Wh.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct VehicleEnergy {
    pub added_wh: Option<f64>,
    pub used_wh: Option<f64>,
}

/// Decide which of the vehicle's totals to keep. `soc_estimate_wh` is the
/// battery-level estimate of energy into the pack, when there is one.
pub fn vehicle_energy(
    totals: BreakdownTotals,
    soc_estimate_wh: Option<f64>,
) -> Option<VehicleEnergy> {
    let positive = |v: Option<f64>| {
        v.filter(|v| v.is_finite() && *v > 0.0)
            .map(|kwh| kwh * 1000.0)
    };
    let added_wh = positive(totals.pack_kwh);
    let used_wh = positive(totals.total_kwh);
    // The pack never takes more than the charger delivered.
    if let (Some(added), Some(used)) = (added_wh, used_wh) {
        if added > used * 1.001 {
            return None;
        }
    }
    let reference = added_wh.or(used_wh)?;
    if let Some(estimate) = soc_estimate_wh.filter(|wh| *wh >= MIN_ESTIMATE_FOR_CHECK_WH) {
        let ratio = reference / estimate;
        if !(MIN_RATIO_TO_ESTIMATE..=MAX_RATIO_TO_ESTIMATE).contains(&ratio) {
            return None;
        }
    }
    Some(VehicleEnergy { added_wh, used_wh })
}

#[derive(Debug, sqlx::FromRow)]
struct SessionRow {
    vehicle_id: Uuid,
    started_at: DateTime<Utc>,
    ended_at: Option<DateTime<Utc>>,
    soc_start: Option<f64>,
    soc_end: Option<f64>,
    capacity_wh: Option<f64>,
    rivian_session_id: Option<String>,
}

/// Replace a completed session's estimated energy with the vehicle's own
/// totals. Returns whether the session changed, so the caller can reprice it.
pub async fn apply_vehicle_energy(pool: &PgPool, session_id: Uuid) -> Result<bool> {
    let Some(row) = sqlx::query_as::<_, SessionRow>(
        r#"SELECT cs.vehicle_id, cs.started_at, cs.ended_at, cs.soc_start, cs.soc_end,
                  v.battery_capacity_wh AS capacity_wh, cs.rivian_session_id
           FROM riviamigo.charge_sessions cs
           JOIN riviamigo.vehicles v ON v.id = cs.vehicle_id
           WHERE cs.id = $1"#,
    )
    .bind(session_id)
    .fetch_optional(pool)
    .await?
    else {
        return Ok(false);
    };
    let Some(ended_at) = row.ended_at else {
        return Ok(false);
    };
    if row.rivian_session_id.is_some() {
        return Ok(false);
    }

    let Some((pack_kwh, total_kwh)) = sqlx::query_as::<_, (Option<f64>, Option<f64>)>(
        r#"SELECT pack_kwh, total_kwh
           FROM timeseries.parallax_charge_breakdown_samples
           WHERE vehicle_id = $1
             AND source_at > $2
             AND source_at <= $3
             AND (pack_kwh IS NOT NULL OR total_kwh IS NOT NULL)
           ORDER BY source_at DESC
           LIMIT 1"#,
    )
    .bind(row.vehicle_id)
    .bind(row.started_at)
    .bind(ended_at + Duration::seconds(END_LOOKAHEAD_SECONDS))
    .fetch_optional(pool)
    .await?
    else {
        return Ok(false);
    };

    let soc_estimate_wh = match (row.soc_start, row.soc_end, row.capacity_wh) {
        (Some(start), Some(end), Some(cap)) if end > start && cap > 0.0 => {
            Some((end - start) / 100.0 * cap)
        }
        _ => None,
    };
    let Some(energy) = vehicle_energy(
        BreakdownTotals {
            pack_kwh,
            total_kwh,
        },
        soc_estimate_wh,
    ) else {
        tracing::debug!(
            session_id = %session_id,
            ?pack_kwh,
            ?total_kwh,
            ?soc_estimate_wh,
            "vehicle-reported charge energy rejected as implausible for this session"
        );
        return Ok(false);
    };

    let changed = sqlx::query(
        r#"UPDATE riviamigo.charge_sessions
           SET energy_added_wh = COALESCE($2, energy_added_wh),
               kwh_added = COALESCE($2 / 1000.0, kwh_added),
               energy_used_wh = COALESCE($3, energy_used_wh),
               avg_charge_rate_kw = CASE
                   WHEN $3::float8 IS NOT NULL AND ended_at > started_at
                   THEN $3::float8 / 1000.0 / (EXTRACT(EPOCH FROM (ended_at - started_at)) / 3600.0)
                   ELSE avg_charge_rate_kw
               END
           WHERE id = $1
             AND rivian_session_id IS NULL
             AND (energy_added_wh IS DISTINCT FROM COALESCE($2, energy_added_wh)
                  OR energy_used_wh IS DISTINCT FROM COALESCE($3, energy_used_wh))"#,
    )
    .bind(session_id)
    .bind(energy.added_wh)
    .bind(energy.used_wh)
    .execute(pool)
    .await?
    .rows_affected()
        > 0;
    if changed {
        tracing::info!(
            session_id = %session_id,
            vehicle_id = %row.vehicle_id,
            pack_kwh = energy.added_wh.map(|wh| wh / 1000.0),
            total_kwh = energy.used_wh.map(|wh| wh / 1000.0),
            "charge session energy set from vehicle-reported totals"
        );
    }
    Ok(changed)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn totals(pack: Option<f64>, total: Option<f64>) -> BreakdownTotals {
        BreakdownTotals {
            pack_kwh: pack,
            total_kwh: total,
        }
    }

    #[test]
    fn uses_vehicle_pack_and_total_over_soc_estimate() {
        // 37% -> 70% on a 121.685 kWh pack, as on the vehicle screen.
        let estimate = (70.0 - 37.0) / 100.0 * 121_685.0;
        let energy = vehicle_energy(totals(Some(44.2), Some(46.2)), Some(estimate)).unwrap();
        assert!((energy.added_wh.unwrap() - 44_200.0).abs() < 0.01);
        assert!((energy.used_wh.unwrap() - 46_200.0).abs() < 0.01);
    }

    #[test]
    fn keeps_total_when_pack_is_missing() {
        let energy = vehicle_energy(totals(None, Some(12.0)), Some(11_000.0)).unwrap();
        assert_eq!(energy.added_wh, None);
        assert!((energy.used_wh.unwrap() - 12_000.0).abs() < 0.01);
    }

    #[test]
    fn rejects_counter_from_another_session() {
        // A stale 60 kWh counter against a 10 kWh battery-level rise.
        assert_eq!(
            vehicle_energy(totals(Some(60.0), Some(63.0)), Some(10_000.0)),
            None
        );
        // A counter that reset before this session's end.
        assert_eq!(
            vehicle_energy(totals(Some(1.0), Some(1.1)), Some(30_000.0)),
            None
        );
    }

    #[test]
    fn small_sessions_skip_the_estimate_check() {
        // One whole-percent step is ~1.2 kWh; the vehicle's 2.1 kWh stands.
        let energy = vehicle_energy(totals(Some(2.1), Some(2.4)), Some(1_216.0)).unwrap();
        assert!((energy.added_wh.unwrap() - 2_100.0).abs() < 0.01);
    }

    #[test]
    fn rejects_pack_above_total_and_empty_totals() {
        assert_eq!(vehicle_energy(totals(Some(20.0), Some(10.0)), None), None);
        assert_eq!(vehicle_energy(totals(Some(0.0), None), None), None);
        assert_eq!(vehicle_energy(totals(None, None), Some(10_000.0)), None);
    }
}
