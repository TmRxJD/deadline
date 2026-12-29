# Changelog

## Unreleased

- Move subscription selection, quota collection and usage holds into standalone [Model Router](https://github.com/TmRxJD/model-router). Replace prior `deadline-route` calls with `model-router` if retaining that workflow. Migrate policy and state together while idle.
- Keep worker choice, resource budgeting and assignment accountability usable with the host alone.

## 0.1.0

- Standalone Deadline skill for time-aware work and evidence-based closeout.
- Local controller for dependency forecasts, milestones, assignments, and verification state.
- Binding reservation, settlement, reconciliation, and transfer at enrolled boundaries, with a protected completion reserve.
- Durable administrative notices and task-attributed telemetry receipts with explicit coverage gaps.
- Optional local Kev classification and Qwen drafts for administrative wording, with separate requester approval or rejection records.
- Optional advice-only worker routing from a private policy and a supplied request. Host dispatch follows the caller's resource admission.
