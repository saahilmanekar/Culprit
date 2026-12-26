-- What's missing from the summaries. The id goes up with each one that's saved, so the lowest is
-- the first to go.
CREATE TABLE gaps (
    id INTEGER PRIMARY KEY,
    -- One bit for each reason, listed at `reason_bit` in gaps.rs.
    reasons INTEGER NOT NULL,
    -- 0 if some of the time in between can have been recorded.
    complete INTEGER NOT NULL CHECK (complete IN (0, 1)),
    combined INTEGER NOT NULL,

    -- All NULL if we don't know when. Only the boot is NULL if we just don't know that. The two
    -- boots are different if the Mac restarted in between.
    start_boot INTEGER REFERENCES boots,
    start_awake_ns INTEGER,
    start_total_ns INTEGER,
    start_wall_ns INTEGER,
    end_boot INTEGER REFERENCES boots,
    end_awake_ns INTEGER,
    end_total_ns INTEGER,
    end_wall_ns INTEGER,

    lost_windows INTEGER NOT NULL,
    lost_minutes INTEGER NOT NULL,
    failed_scans INTEGER NOT NULL,
    skipped_scans INTEGER NOT NULL,
    too_big_scans INTEGER NOT NULL
) STRICT;

-- Saving the same one twice must not count it twice.
CREATE UNIQUE INDEX one_gap ON gaps (
    reasons, ifnull(start_boot, 0), ifnull(start_awake_ns, -1), ifnull(start_total_ns, -1),
    ifnull(end_boot, 0), ifnull(end_awake_ns, -1), ifnull(end_total_ns, -1),
    lost_windows, lost_minutes
);
