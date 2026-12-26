# Culprit
**Status:** early development. So far `culprit daemon` records what each app and coding-agent session uses, and saves summaries on your Mac. It can't show or explain them yet. The rest of this page describes what I'm building.

A background monitor for developer Macs that records process and memory activity and points out what most likely contributed to each slowdown. It groups processes by coding-agent session and project, identifies the workload that triggered memory pressure, and flags processes left behind by ended sessions. Built in Rust, runs locally without root, and exposes results through a CLI, a menu bar app, and an MCP server.
