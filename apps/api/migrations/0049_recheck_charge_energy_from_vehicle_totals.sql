-- Re-check completed charging sessions that have vehicle-reported energy.
--
-- A completed session's energy was the battery-level delta times usable
-- capacity, which reads several percent below the totals the vehicle reports
-- in Parallax's charge_session_breakdown (energy into the pack, and the total
-- taken from the charger). `services::charge_energy` now stores the vehicle's
-- totals whenever the window check runs. Clearing `charging_window_checked_at`
-- lets the startup check apply them to past sessions and reprice them.
-- Sessions with a Rivian charge-history record keep the energy Rivian billed.

UPDATE riviamigo.charge_sessions cs
SET charging_window_checked_at = NULL
WHERE cs.ended_at IS NOT NULL
  AND cs.charging_window_checked_at IS NOT NULL
  AND cs.rivian_session_id IS NULL
  AND EXISTS (
      SELECT 1
      FROM timeseries.parallax_charge_breakdown_samples b
      WHERE b.vehicle_id = cs.vehicle_id
        AND b.source_at > cs.started_at
        AND b.source_at <= cs.ended_at + interval '5 minutes'
        AND (b.pack_kwh IS NOT NULL OR b.total_kwh IS NOT NULL)
  );
