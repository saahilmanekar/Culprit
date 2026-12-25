-- Who used something. How much is in the tables of summaries.sql.

-- One for each time the Mac started. macOS makes up a random ID every time.
CREATE TABLE boots (
    id INTEGER PRIMARY KEY,
    boot_id TEXT NOT NULL UNIQUE
) STRICT;

-- Everything that has rows. Never a path, not even as a replacement for a missing name.
CREATE TABLE workloads (
    id INTEGER PRIMARY KEY,
    kind TEXT NOT NULL CHECK (kind IN (
        'session',    -- name is the agent, process is the one that started it
        'app',        -- name is the bundle ID
        'app folder', -- an app without one; name is only the last part of its path
        'process',
        'system', 'other', 'unmeasured', 'rest'
    )),
    -- NULL if it's unknown. Two app folders can share a name and still be different apps.
    name TEXT,
    -- Only for sessions and processes. macOS reuses PIDs, so it takes all three.
    boot INTEGER REFERENCES boots,
    pid INTEGER,
    started_at_us INTEGER,
    CHECK ((kind IN ('session', 'process')) = (boot IS NOT NULL)),
    CHECK ((boot IS NULL) = (pid IS NULL) AND (boot IS NULL) = (started_at_us IS NULL))
) STRICT;
CREATE UNIQUE INDEX one_session ON workloads (boot, pid, started_at_us, name)
    WHERE kind = 'session';
CREATE UNIQUE INDEX one_process ON workloads (boot, pid, started_at_us)
    WHERE kind = 'process';
CREATE UNIQUE INDEX one_of_each ON workloads (kind, ifnull(name, ''))
    WHERE kind NOT IN ('session', 'process', 'app folder');
