-- Made twice, once for windows and once for minutes, with those names in place of {summaries} and
-- {rows}. They're apart because a minute already includes its windows.
--
-- An amount is NULL if nothing was measured, never 0. Numbers ending in _ns are nanoseconds.

-- In order of time by boot and start_awake_ns. The id says nothing about the order.
CREATE TABLE {summaries} (
    id INTEGER PRIMARY KEY,
    boot INTEGER NOT NULL REFERENCES boots,
    start_awake_ns INTEGER NOT NULL,
    start_total_ns INTEGER NOT NULL,
    start_wall_ns INTEGER NOT NULL,
    end_awake_ns INTEGER NOT NULL,
    end_total_ns INTEGER NOT NULL,
    end_wall_ns INTEGER NOT NULL,

    windows INTEGER NOT NULL,
    steps INTEGER NOT NULL,
    continuous_steps INTEGER NOT NULL,
    longest_step_ns INTEGER NOT NULL,
    slow_scans INTEGER NOT NULL,
    missed_failed INTEGER NOT NULL,
    missed_skipped INTEGER NOT NULL,
    missed_too_big INTEGER NOT NULL,
    missed_first_awake_ns INTEGER,
    missed_first_total_ns INTEGER,
    missed_first_wall_ns INTEGER,
    missed_last_awake_ns INTEGER,
    missed_last_total_ns INTEGER,
    missed_last_wall_ns INTEGER,

    -- What came right after, if that's why it ended. 'awake' means the core count changed.
    interrupted_by TEXT CHECK (
        interrupted_by IN ('awake', 'slept', 'restarted', 'unknown boot', 'invalid')
    ),
    interrupted_awake_ns INTEGER,
    interrupted_asleep_ns INTEGER,
    interrupted_failed INTEGER,
    interrupted_skipped INTEGER,
    interrupted_too_big INTEGER,
    interrupted_first_awake_ns INTEGER,
    interrupted_first_total_ns INTEGER,
    interrupted_first_wall_ns INTEGER,
    interrupted_last_awake_ns INTEGER,
    interrupted_last_total_ns INTEGER,
    interrupted_last_wall_ns INTEGER,

    -- How many workloads are in the 'rest' row, by kind.
    rest_sessions INTEGER,
    rest_apps INTEGER,
    rest_singles INTEGER,

    mac_samples INTEGER NOT NULL,
    mac_start_awake_ns INTEGER,
    mac_end_awake_ns INTEGER,
    mac_longest_gap_ns INTEGER NOT NULL,
    mac_cpu_ns INTEGER,
    mac_cpu_measured_ns INTEGER NOT NULL,
    mac_peak_cores REAL,
    mac_swapped_in INTEGER,
    mac_swapped_out INTEGER,
    mac_compressed INTEGER,
    mac_decompressed INTEGER,
    mac_memory_measured_ns INTEGER NOT NULL,
    -- 1 normal, 2 warning, 4 critical, as macOS numbers them.
    mac_worst_pressure INTEGER CHECK (mac_worst_pressure IN (1, 2, 4)),
    mac_pressure_samples INTEGER NOT NULL,
    mac_swap_used INTEGER,

    -- Programs waiting for a core. See contention.rs. The slowdown is runnable / cpu. The counts
    -- are one for each process in each measured step. Contended steps go by limits that can
    -- change, so for a judgment, start from the amounts.
    contention_steps INTEGER NOT NULL,
    contention_judged_steps INTEGER NOT NULL,
    contention_contended_steps INTEGER NOT NULL,
    contention_cpu_ns INTEGER,
    contention_runnable_ns INTEGER,
    contention_highest_slowdown REAL,
    contention_counted INTEGER NOT NULL,
    contention_mostly_idle INTEGER NOT NULL,
    contention_low_priority INTEGER NOT NULL,
    contention_unavailable INTEGER NOT NULL,
    contention_invalid INTEGER NOT NULL,
    contention_gone INTEGER NOT NULL,

    -- Whether other users' processes could be measured, at the end. See LedgerCheck.
    ledger_memory TEXT NOT NULL CHECK (
        ledger_memory IN ('unavailable', 'unchecked', 'passed', 'failed')
    ),
    ledger_cpu TEXT NOT NULL CHECK (
        ledger_cpu IN ('unavailable', 'unchecked', 'passed', 'failed')
    ),

    -- Saving the same one twice must not count it twice.
    UNIQUE (boot, start_awake_ns)
) STRICT;

CREATE TABLE {rows} (
    summary INTEGER NOT NULL REFERENCES {summaries},
    workload INTEGER NOT NULL REFERENCES workloads,
    windows INTEGER NOT NULL,
    most_processes INTEGER NOT NULL,
    unconfirmed_exits INTEGER NOT NULL,
    listed_scans INTEGER NOT NULL,
    listed_ns INTEGER NOT NULL,

    cpu_ns INTEGER,
    cpu_measured_ns INTEGER NOT NULL,
    cpu_peak_cores REAL,
    cpu_taken INTEGER NOT NULL,
    cpu_expected INTEGER NOT NULL,
    -- One bit for each source, listed at `source_bit` in summaries.rs. Several mean a mix.
    cpu_sources INTEGER NOT NULL,

    memory_sum INTEGER,
    memory_measured_scans INTEGER NOT NULL,
    memory_peak INTEGER,
    memory_taken INTEGER NOT NULL,
    memory_expected INTEGER NOT NULL,
    memory_sources INTEGER NOT NULL,

    -- CPU of children that exited. Never add these together or to cpu_ns.
    credited_ns INTEGER NOT NULL,
    credited_since_awake_ns INTEGER,
    -- Not evidence of anything.
    set_aside_ns INTEGER NOT NULL,
    found_unknown INTEGER NOT NULL,

    PRIMARY KEY (summary, workload)
) STRICT, WITHOUT ROWID;
