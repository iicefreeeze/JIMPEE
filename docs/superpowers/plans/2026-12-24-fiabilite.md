# Fiabilité : plan d'implémentation

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:executing-plans to implement this plan task-by-task.

**Goal:** rendre fiables le son, les appareils, les réglages, l'autostart et les mises à jour.
**Architecture:** la logique va dans de petites unités pures, testées sous Linux et Windows ; le code WASAPI les utilise.
**Tech Stack:** Rust 2021, `windows` 0.58, `rtrb` 0.3, serde.
**Spec:** `docs/superpowers/specs/2026-12-24-fiabilite-design.md`

## Global Constraints
- Aucune nouvelle dépendance. Aucune allocation ajoutée par bloc audio.
- Interface en anglais. Un `config.json` 0.1.3 se charge sans perte.

## Review Focus
- Son très court (< 20 ms) ou fin de son : entièrement joué, pas gardé pour le son suivant.
- PC en veille ou bloqué : reprise immédiate, sans rafale de rattrapage.
- Micro occupé par une autre app : le reste du son n'est pas interrompu.
- Fichier de réglages vide ou tronqué : mis de côté, l'app démarre.
- Deux sauvegardes en même temps : le fichier reste lisible.

### Task 1: Compilation portable
**Files:** `.cargo/config.toml`, `scripts/build_release.ps1`
- [ ] Retirer `target-dir`. Le script place la compilation dans `%LOCALAPPDATA%\jimpee-target` seulement si le
      chemin du projet contient un espace et que `CARGO_TARGET_DIR` est vide, puis lit les binaires à cet endroit.
- [ ] `cargo test` marche sous Linux sans variable. Commit.

### Task 2: Réglages
**Files:** `crates/audio-core/src/{config,model,lib}.rs`, structures de réglages de `crates/audio-dsp/src`
**Produces:** `load_config_from(&Path) -> LoadedConfig`, `load_config_report() -> LoadedConfig`,
`save_config_to(&Path, &JimpeeConfig)`, `struct LoadedConfig { config, first_run: bool, set_aside: Option<PathBuf> }`
- [ ] Tests : `every_missing_field_falls_back_without_losing_the_rest` (retire chaque clé une à une),
      `missing_channel_is_restored`, `unreadable_file_is_set_aside`, `concurrent_saves_stay_readable`, `first_run_is_reported`.
- [ ] `#[serde(default)]` sur chaque structure ; écriture protégée par verrou, `sync_all` puis renommage. Commit.

### Task 3: Rythme et lecteur élastique
**Files:** créer `crates/audio-windows/src/pacing.rs`
**Produces:** `BlockPacer::{new(Duration, Instant), wait_time(Instant) -> Option<Duration>}` ;
`ElasticReader::{new(Consumer<f32>, channels), read(&mut [f32], downstream_frames: usize) -> ReadOutcome, discard_all()}` ;
`enum ReadOutcome { Block, NotReady }`
- [ ] Tests : 100 blocs/s malgré des réveils en retard ; reprise après veille ; flux identique sans dérive ;
      dérive de ±500 ppm pendant 10 min simulées sans trou ni saut ; son court entièrement rendu.
- [ ] Implémenter. Commit.

### Task 4: Moteur
**Files:** `crates/audio-windows/src/engine.rs`
- [ ] Mixage sur `BlockPacer`, entrées et sorties sur `ElasticReader`, 500 ms de silence envoyé après le dernier son. Commit.

### Task 5: Appareils
**Files:** `crates/audio-windows/src/{devices,engine,soundboard,studio,clips}.rs`, `crates/jimpee-app/src/main.rs`
**Produces:** `resolve_endpoints(&JimpeeConfig, &[AudioDeviceInfo]) -> EndpointPlan` (`PartialEq`),
`AudioEngine::endpoint_plan()`, `PlanWatcher::observe(current, seen) -> bool`, `ClipRecorder::reopen_audio()`
- [ ] Tests : appareil choisi présent, absent, revenu ; Stream Mix absent reste muet ; boucle évitée ; un relevé isolé ne relance rien.
- [ ] Chaque flux WASAPI signale sa perte et réessaie seul chaque seconde ; l'app relance le moteur quand le plan change. Commit.

### Task 6: Démarrage avec Windows
**Files:** `crates/audio-core/src/model.rs`, `crates/jimpee-app/src/main.rs`
**Produces:** `JimpeeConfig::start_with_windows: Option<bool>`, `resolve_autostart(pref, first_run, currently_on) -> bool`
- [ ] Test de la table de décision. Commit.

### Task 7: Nom de l'antibruit
- [ ] Test de `AiNoiseModel::label()`, utilisé par l'onglet Mic. Commit.

### Task 8: Mises à jour
**Produces:** `verify_checksum(checksums: Option<&str>, asset: &str, actual: &str) -> Result<(), String>`
- [ ] Tests : absente, illisible, autre fichier, différente, correcte. Commit.

### Task 9: Vérification
- [ ] Nouveaux tests dans la CI ; tests Linux, compilation Windows, tests Windows sous Wine ; relecture du diff ; push.
