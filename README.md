# Culprit
**Status:** early development. So far `culprit daemon` records what each app and coding-agent session uses, and saves summaries on your Mac. It can't show or explain them yet. The rest of this page describes what I'm building.

A background monitor for developer Macs that records process and memory activity and points out what most likely contributed to each slowdown. It groups processes by coding-agent session and project, identifies the workload that triggered memory pressure, and flags processes left behind by ended sessions. Built in Rust, runs locally without root, and exposes results through a CLI, a menu bar app, and an MCP server.

## What it can't measure
- **Other users' and system processes** can only be measured without root through `ledger`, a macOS call that Apple doesn't document. Any macOS update could change or remove it. So far it has only been tried on Apple silicon with macOS 15.
- **Before those numbers are used,** Culprit compares `ledger` with the documented call on your own processes, separately for memory and CPU, and again every 10 minutes. If they don't match, it leaves that part out until it's restarted. Without `ledger`, everything else still works. Until there has been enough CPU use to compare, those processes show no CPU.
- **How much it can measure differs** from Mac to Mac and from moment to moment. Every summary says how many readings it got and where they came from. CPU that no process accounts for is only an approximate remainder.
- **Waiting for the CPU** is only known for your own processes. `ledger` doesn't change that.
