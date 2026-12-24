# Culprit
**Status:** early development. So far it can list processes and trace each one back to the coding-agent session that started it. The rest of this page describes what I'm building.

A background monitor for developer Macs that records process and memory activity and explains what caused each slowdown. It groups processes by coding-agent session and project, identifies the workload that triggered memory pressure, and flags processes left behind by ended sessions. Built in Rust, runs locally without root, and exposes results through a CLI, a menu bar app, and an MCP server.
