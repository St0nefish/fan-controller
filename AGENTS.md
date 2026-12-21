# Agents Guide

Instructions for AI coding agents working in this repository.

## Purpose

A config-driven fan controller, shipped as a NixOS module (see `docs/design.md`).
Status: first implementation (Rust crate, Nix flake, NixOS module) written; not deployed, and
no fan has been written by it on any host. Checks: `cargo fmt`, `cargo clippy -- -D warnings`,
`cargo test`, `nix flake check`.

## Hard rules

- **Never write to a fan, the EC or a BMC** from an agent session, and never run a command
  that would. Monitor-only and read-only probes (`sensors`, reading `/sys/class/hwmon`,
  `framework_tool` read commands) are fine. The first fan write is done with the operator
  physically present.
- Any controller failure must end in the firmware's automatic fan control, never a fixed
  manual duty (the Framework EC has no watchdog). Do not weaken that in a change.
- The design in `docs/design.md` is the single home of the design. Keep its Decisions and
  Open decisions sections current; state unresolved questions as OPEN.

## Workflow

Default branch is `master`. Check with the repository owner for the workflow (direct commits or
pull requests) before pushing. A bad commit is fixed by another commit or a revert.

## Conventions

- Do not cite source line numbers in docs or comments; cite the file path plus a symbol or
  section name.
- No `.bak`/`.orig` files. Do not leave scratch files in the tree.
