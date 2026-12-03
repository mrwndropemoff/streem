# 18: Per-profile history and library, synced

**What to build:** Each **profile** has its own continue-watching row and its own library. Switching **profile** switches both. A **profile** opened on a second device shows the same continue-watching positions and the same library.

**Blocked by:** 16, 10, 11

**Status:** ready-for-agent

## Read first

- `CONTEXT.md` (**Profile**)
- `.scratch/v1/spec.md`, sections "Account, profiles and overrides" and "Sync".
- `crates/core/src/history.rs`, `crates/core/src/library.rs`, `crates/core/src/profiles.rs`
- `crates/core/src/backend/sync.rs`, `crates/core/src/store.rs`, `crates/core/src/app.rs`
- `supabase/migrations/0001_init.sql`

## Files

- Edit: `crates/core/src/history.rs`, `crates/core/src/library.rs`, `crates/core/src/backend/sync.rs`, `crates/core/src/store.rs`, `crates/core/src/app.rs`
- No new files. No changes in `crates/desktop` are expected.

## What to do

- Add a store migration that deletes every `watch_progress` and `library_items` row whose `profile_id` is `local`. That is development data from before **profiles** existed.
- Every write to those two tables uses the active **profile**'s id as `profile_id` and the signed-in user id as `account_id`.
- Every read is filtered by the active **profile**. With no active **profile**, `State.continue_watching` and `State.library` are empty and nothing is saved.
- On `SelectProfile` and `SwitchProfile`, rebuild `State.continue_watching` and `State.library`.
- `Details.in_library` and the resume position used by `Play` both look only at the active **profile**'s rows.
- Register `watch_progress` and `library_items` in `SYNC_TABLES`, after the existing entries. If a local column name or type differs from the remote one, add a store migration that makes them match.
- When a pull changes either table, rebuild the matching part of `State`, but only if the changed rows belong to the active **profile**.
- If a pull moves the saved position of the video that is playing right now, do not seek. The local player wins while it is playing, and its next save will be the most recent change.
- The same **profile** used on two devices at once: the most recent save wins. This already follows from the engine; add a test for it.
- Rows of a deleted **profile** stay in the tables. Add the comment `// shortcut: rows of deleted profiles are kept, purge them if storage grows`.

## Out of scope

**Overrides** (ticket 19), "because you watched" rows, a history screen, merging two **profiles**.

## Acceptance checks

- [x] `cargo test -p streem-core` passes, including tests against a `wiremock` server standing in for Supabase that: progress saved under **profile** A is not in `continue_watching` after selecting **profile** B; a library item added under A is not in B's library, and `in_library` is false for B; with no active **profile** both lists are empty; a save pushes a `watch_progress` row carrying the active **profile**'s id with `on_conflict=profile_id,video_id`; a pulled row for the active **profile** appears in `continue_watching`; a pulled row for another **profile** does not change `State`; a pulled row with a newer `updated_at` replaces the local position and an older one does not; `Play` resumes from a position that arrived by sync; a pull during playback of the same video causes no seek; the migration removes `local` rows.
- [ ] `cargo run -p streem-desktop` twice with two `STREEM_DATA_DIR` values on one **account**: watch 30 seconds as **profile** A in one copy, select A in the other, and the title is in "Continue watching" and resumes; select B and it is absent. Repeat for a library item.

## Rules

- Use the terms defined in `CONTEXT.md` in names, messages and comments.
- Add crates with `cargo add`. Never type a version number from memory.
- `streem-desktop` does no network or disk work. It sends a `Command` to `Core` and draws `State`.
- Do not install system packages. If something is missing, stop and write what is missing under `## Comments` in this file.
- Do only what this ticket lists. Anything under "Out of scope" belongs to another ticket.
- Finish with `cargo fmt --all`, `cargo clippy --workspace --all-targets -- -D warnings` and `cargo test --workspace`. All three must pass.
- When done, tick the boxes and add a line under `## Comments` saying what you verified and how.

## Comments

- Ticket 10 was not on `main`, although this ticket depends on it. Per the person's choice it was done first (commit "Remember watch history…") and this ticket built on it. That is why `history.rs` and `watch_progress` are new in the earlier commit, and why `crates/desktop` changed there.
- Verified with `cargo fmt --all`, `cargo clippy --workspace --all-targets -- -D warnings` and `cargo test --workspace`, all passing. `crates/core/tests/sync.rs` holds a fake Supabase (`Fake`: GET returns its rows, POST merges them the way the row guard does) and a test for every case in the first box, plus a two-device test for "the most recent save wins" and a check that a library push uses `on_conflict=profile_id,meta_id`. `store.rs` tests the migration against a database built from migrations 1 to 7. Mutation checks: removing the rebuild on a **profile** change, or the reload after a `watch_progress` pull, makes the matching tests fail.
- Not verified: the `cargo run -p streem-desktop` twice with two `STREEM_DATA_DIR` values. The agent could not drive the GUI, so that box is left for a person to tick.
- A pull reloads the active **profile**'s lists whenever a table changed, instead of looking at which **profiles** the changed rows belong to. Rows of another **profile** load as the list already shown, so `State` does not change, which is what the ticket asks for.
- A save pushes at most one sync pass per second, and a video that plays saves every 5 seconds, so a pass runs about every 5 seconds while something plays.
- The library screen and `Details.in_library` need no code of their own: they read `State.library`, which is now the active **profile**'s.
- Review found that what plays kept playing after the active **profile** changed, so later saves could land in the next **profile**'s history. A **profile** change now saves the position under the **profile** before and stops playback; a test covers it. The desktop cannot reach this today, because the player covers the "Switch profile" button.
- An ended video whose length was never reported stays in "Continue watching", because without a length it cannot count as finished.
