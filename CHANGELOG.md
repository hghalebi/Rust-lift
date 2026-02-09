# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project aims to follow [Semantic Versioning](https://semver.org/).

## [Unreleased]

## [2.0.2](https://github.com/hghalebi/rustlift/compare/v2.0.1...v2.0.2) - 2026-02-09

### Added

- Add automated publishing workflow & docs.rs config

### Fixed

- *(ci)* Corret release-plz.toml syntax
- Use correct release-plz action name

### Other

- Setup release-plz for automated releases
- Bump version to 2.0.2

### Removed

- Removed `SOURCE_AVAILABLE_CHECKLIST.md`. Use `RELEASE.md` and the repository docs instead.

## [2.0.1] - 2026-02-08

### Added

- Source-available readiness documents:
  - `CONTRIBUTING.md`
  - `CODE_OF_CONDUCT.md`
  - `SECURITY.md`
  - `SUPPORT.md`
  - GitHub issue and pull request templates
  - `RELEASE.md`

### Changed

- CI workflow now runs formatting, clippy, tests, doctests, and docs generation.
- Source wording is now consistently "source-available" across project docs and license text.

## [2.0.0] - 2026-02-08

### Added

- Typestate-driven deployment pipeline for Azure Web Apps.
- Cross-compilation and zip-based deployment flow.
- Health verification and retry/resilience layer.
