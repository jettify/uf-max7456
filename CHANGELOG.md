# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [0.1.0](https://github.com/jettify/uf-max7456/releases/tag/v0.1.0) - 2026-12-14

### Added

- Api ergonomics.
- Refactor sans io ([#7](https://github.com/jettify/uf-max7456/issues/7))
- Stall recovery ([#6](https://github.com/jettify/uf-max7456/issues/6))
- Upload multiple glyphs
- Move cell sync markers into driver, make screen hold only frame.
- Upload font. ([#3](https://github.com/jettify/uf-max7456/issues/3))
- Batched writes.
- Chunked flush.
- Validate config before inside init. ([#2](https://github.com/jettify/uf-max7456/issues/2))
- Unify error handling ([#1](https://github.com/jettify/uf-max7456/issues/1))
- Screen buffer.
- Harden error handling.
- Dedupliate async and blocking logic.
- Use type state pattern for driver init.
- Elaborate config options, add write display methods.
- Cover async path with tests.
- Implement driver init.
- Implemente read/write registers.
- Add CI and more project organization.
- Add scafolding and depedencies.
- Initial prject setup.

### Fixed

- Fix issue with pending restore check.
- Fix issue with clear display register.

### Other

- Strict lints.
- Split blocking and assync bus module.
- Prefere mod.rs insstead bus.rs
- Better mocked example.
- More descriptive cargo toml.
- Update readme.
