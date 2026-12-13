# Luminode desktop app

Tauri 2 shell: Svelte 5 frontend in `src/`, Rust core in `src-tauri/src/`.
See the [repository README](../README.md) for architecture, build
instructions, and design decisions, and `src-tauri/src/lib.rs` for how the
core's threads and tasks are wired together.

```sh
npm ci
npm run tauri dev     # develop
npm run tauri build   # release bundle
npm run check         # svelte-check
```

## Frontend regression tests

Use the Node version in the [repository prerequisites](../README.md#prerequisites).
Run these commands from the app directory after installing dependencies.

```sh
npx playwright install webkit
npm run build
npm test
```

Playwright serves the production build on the loopback interface. The WebKit
tests exercise settings, rules, schedules, animation editing and the minimum
720 × 560 window with simulated Tauri commands. They leave real settings and
credentials alone. Native dialogs, login items, the OS keychain and USB hardware
still need a desktop smoke test.
