import { expect, test as base, type Page } from "@playwright/test";

const test = base.extend<{ legacy: boolean }>({ legacy: [false, { option: true }] });

type Call = { command: string; args: Record<string, unknown> };
declare global {
  interface Window {
    calls: Call[];
    emitLive: () => void;
    failCommand?: string;
    dialogReply?: "Ok" | "Cancel";
  }
}

async function calls(page: Page, name: string) {
  return page.evaluate((key) => window.calls.filter((c) => c.command === key).map((c) => c.args), name);
}

test.beforeEach(async ({ page, legacy }) => {
  // Exercise the shipped static client without serial hardware, OS dialogs,
  // network credentials or writes to the user's desktop configuration.
  await page.addInitScript((legacy) => {
    window.calls = [];
    const animation = {
      id: 1, name: "Progress", builtin: true, durationMs: 2500,
      spec: {
        effect: "dual_progress", color: [255, 80, 20], color2: [20, 40, 255],
        level: 0.8, speed: 0.5, progress: legacy ? null : 0.3, progress2: legacy ? null : 0.7, keyframes: null,
      },
    };
    const rules = [1, 2].map((id) => ({
      id, name: id === 1 ? "Build" : "Deploy", source: "cli", eventType: "progress",
      clearEventType: "progress_done", enabled: true, priority: legacy && id === 1 ? 10_000 : 30 - 10 * id,
      animationId: 1, durationMs: null,
      policy: { profile: "Default", payloadPath: null, payloadEquals: null, cooldownMs: null },
    }));
    const live = { logId: 2, source: "time", type: "sunset", ts: 1200, payload: {} };
    const replies: Record<string, unknown> = {
      get_status: { connected: false, port: null },
      get_app_settings: {
        power: true, brightness: 220, brightnessCap: 100, gain: [255, 255, 255],
        idleDimMinutes: 0, accent: "#E8A33D", reversed: false, startMinimized: false, autostart: false,
      },
      list_candidates: [{ port: "/dev/cu.usbmodem1234", product: "Micro" }],
      list_animations: [animation], list_triggers: rules,
      list_schedules: [{ id: 1, name: "Evening", time: "19:00", action: "emit", eventType: "sunset", animationId: null, enabled: true }],
      list_profiles: ["Default", "Work"], get_active_profile: "Default",
      get_quiet_hours: { enabled: false, start: legacy ? "07:00" : "21:00", end: "07:00" },
      get_idle_mode: "animation", get_idle_animation: 1,
      get_active: { activeName: "Idle (Progress)", overlays: [], snoozedUntilMs: null, quietHoursActive: false },
      recent_events: [live, { logId: 1, source: "cli", type: "run_started", ts: 1200, payload: { value: "x".repeat(200) } }],
      preview_animation: { frames: ["ff8010".repeat(33)], durationMs: 500 },
      has_secret: true, integration_health: [], integration_catalog: [],
      hook_status: [{ agent: "claude", name: "Claude Code", status: "missing", items: [], configPath: "/Users/" + "a".repeat(80) + "/settings.json" }],
      known_devices: [], can_undo_import: false, firmware_compatibility: null,
    };
    const callbacks: Array<(event: unknown) => void> = [];
    Object.assign(window, {
      __TAURI_INTERNALS__: {
        transformCallback: (callback: (event: unknown) => void) => callbacks.push(callback) - 1,
        invoke: async (command: string, args: Record<string, unknown> = {}) => {
          window.calls.push({ command, args: JSON.parse(JSON.stringify(args)) });
          if (command === window.failCommand) throw new Error("Test write failed");
          if (command === "plugin:event|listen" && args.event === "bus:event") {
            window.emitLive = () => callbacks[args.handler as number]({ payload: live });
            window.emitLive();
          }
          if (command === "plugin:dialog|message") return window.dialogReply ?? "Cancel";
          if (command === "reorder_triggers") {
            replies.list_triggers = (args.ids as number[]).map((id, idx) => ({
              ...rules.find((r) => r.id === id), priority: 20 - idx * 10,
            }));
          }
          return structuredClone(replies[command] ?? null);
        },
      },
    });
  }, legacy);
  await page.goto("/");
  await expect(page.getByText("Idle (Progress)", { exact: true })).toBeVisible();
});

test("history keeps distinct events in the same millisecond and deduplicates live rows", async ({ page }) => {
  await page.getByRole("button", { name: "Settings" }).click();
  await page.getByText("Advanced — simulate & event log").click();
  const rows = page.locator(".log li");
  await expect(rows).toHaveCount(2);
  await page.evaluate(() => window.emitLive());
  await expect(rows).toHaveCount(2);
  await expect(rows.first()).toContainText("time/sunset");
  await expect(rows.last()).toContainText("cli/run_started");
});

test("minimum window fits all sections, long paths and event payloads", async ({ page }) => {
  await page.setViewportSize({ width: 720, height: 560 });
  for (const name of ["Overview", "Rules", "Devices", "Settings"]) {
    await page.getByRole("button", { name, exact: true }).click();
    if (name === "Rules") await page.getByRole("button", { name: "Edit rule" }).first().click();
    if (name === "Settings") await page.getByText("Advanced — simulate & event log").click();
    const clipped = await page.locator("main, .card, .rule-card, .log, .sidebar").evaluateAll((els) =>
      els.filter((e) => e.scrollWidth > e.clientWidth + 1).map((e) => e.className));
    expect.soft(clipped, name).toEqual([]);
  }
});

test("editing a gauge preserves both progress values and releases the preview on navigation", async ({ page }) => {
  await page.getByRole("button", { name: "Rules" }).click();
  await page.getByRole("button", { name: "Edit animation" }).click();
  await page.getByText("Try on strip").click();
  await page.getByRole("button", { name: "Overview" }).click();
  expect(await calls(page, "set_editor_preview")).toEqual([
    { spec: expect.objectContaining({ progress: 0.3, progress2: 0.7 }) }, { spec: null },
  ]);
  await page.getByRole("button", { name: "Rules" }).click();
  await page.getByRole("button", { name: "Save", exact: true }).click();
  expect((await calls(page, "update_animation"))[0]).toMatchObject({
    durationMs: 2500, spec: { progress: 0.3, progress2: 0.7 },
  });
});

test("toggling quiet hours uses the saved times and discards invalid drafts", async ({ page }) => {
  await page.getByRole("button", { name: "Settings" }).click();
  const toggle = page.getByRole("switch", { name: "Quiet hours" });
  const save = page.getByRole("button", { name: "Save times" });
  await toggle.click();
  await page.getByLabel("From").fill("19:30");
  await save.click();
  await page.getByLabel("Until").fill("19:30");
  await expect(save).toBeDisabled();
  await toggle.click();
  await toggle.click();
  await expect(page.getByLabel("Until")).toHaveValue("07:00");
  expect(await calls(page, "set_quiet_hours")).toEqual([
    { enabled: true, start: "21:00", end: "07:00" },
    { enabled: true, start: "19:30", end: "07:00" },
    { enabled: false, start: "19:30", end: "07:00" },
    { enabled: true, start: "19:30", end: "07:00" },
  ]);
});

test.describe("settings from earlier versions", () => {
  test.use({ legacy: true });

  test("a rule can be added when another already has maximum priority", async ({ page }) => {
    await page.getByRole("button", { name: "Rules" }).click();
    await page.getByRole("button", { name: "+ Add rule" }).click();
    await page.getByPlaceholder("rule name…").fill("Package");
    await page.getByLabel("Event type", { exact: true }).fill("package");
    await page.getByRole("button", { name: "Save rule" }).click();
    expect((await calls(page, "save_trigger"))[0]).toMatchObject({ trigger: { priority: 10_000 } });
  });

  test("quiet hours can be re-enabled after equal times were saved", async ({ page }) => {
    await page.getByRole("button", { name: "Settings" }).click();
    await page.getByRole("switch", { name: "Quiet hours" }).click();
    expect(await calls(page, "set_quiet_hours")).toEqual([{ enabled: true, start: "22:00", end: "07:00" }]);
    await expect(page.getByLabel("From")).toHaveValue("22:00");
    await expect(page.getByLabel("Until")).toHaveValue("07:00");
  });

  test("renaming an unset gauge preserves null and setting one slider to zero is explicit", async ({ page }) => {
    await page.getByRole("button", { name: "Rules" }).click();
    const edit = page.getByRole("button", { name: "Edit animation" });
    const editor = page.locator(".rule-expanded");
    const save = editor.getByRole("button", { name: "Save", exact: true });
    await edit.click();
    await editor.getByLabel("Name").fill("Renamed");
    await save.click();
    expect((await calls(page, "update_animation"))[0]).toMatchObject({
      name: "Renamed", spec: { progress: null, progress2: null },
    });
    await edit.click();
    await editor.getByLabel("Right %").fill("42");
    await editor.getByLabel("Right %").fill("0");
    await save.click();
    expect((await calls(page, "update_animation"))[1]).toMatchObject({
      spec: { progress: null, progress2: 0 },
    });
  });
});

test("an open editor saves the new priority after moving the rule", async ({ page }) => {
  await page.getByRole("button", { name: "Rules" }).click();
  await page.getByRole("button", { name: "Edit rule" }).first().click();
  await page.getByRole("button", { name: "Move Build down" }).click();
  await page.getByRole("button", { name: "Save rule" }).click();
  expect(await calls(page, "reorder_triggers")).toEqual([{ ids: [2, 1] }]);
  expect((await calls(page, "save_trigger"))[0]).toMatchObject({ trigger: { id: 1, priority: 10 } });
});

test("cap changes preserve the requested brightness and the only device is selectable", async ({ page }) => {
  await page.getByRole("button", { name: "Devices" }).click();
  await page.getByLabel("Serial port").selectOption("/dev/cu.usbmodem1234");
  expect(await calls(page, "adopt_device")).toHaveLength(1);
  await page.getByRole("slider", { name: "Brightness cap" }).fill("70");
  await expect(page.getByRole("slider", { name: "Brightness", exact: true })).toHaveValue("220");
  expect(await calls(page, "set_brightness_cap")).toEqual([{ value: 70 }]);
});

test("a failed port selection can be retried without navigating away", async ({ page }) => {
  await page.getByRole("button", { name: "Devices" }).click();
  await page.evaluate(() => { window.failCommand = "adopt_device"; });
  const port = page.getByLabel("Serial port");
  await port.selectOption("/dev/cu.usbmodem1234");
  await expect(page.getByText(/Test write failed/)).toBeVisible();
  await expect(port).toHaveValue("");
  await page.evaluate(() => { window.failCommand = undefined; });
  await port.selectOption("/dev/cu.usbmodem1234");
  expect(await calls(page, "adopt_device")).toHaveLength(2);
});

test("theme and scene changes use the selected value and survive navigation", async ({ page }) => {
  await page.getByRole("button", { name: "Settings" }).click();
  await page.getByLabel("Theme").selectOption("light");
  await page.getByLabel("Idle dimming").selectOption({ label: "20 min" });
  expect(await calls(page, "set_idle_dim")).toEqual([{ minutes: 20 }]);
  const swatch = page.getByRole("button", { name: "Accent #4ade80" });
  await swatch.click();
  await expect(swatch).toHaveAttribute("aria-pressed", "true");
  await expect(page.locator(".nav-row.selected .nav-dot")).toHaveCSS("background-color", "rgb(74, 222, 128)");
  await expect(page.locator("html")).toHaveAttribute("data-theme", "light");
  await page.getByRole("button", { name: "Rules" }).click();
  const idle = page.getByTitle("What the strip shows when idle");
  await idle.selectOption({ label: "Claude usage (session | weekly)" });
  await idle.selectOption({ label: "Progress" });
  expect(await calls(page, "set_idle_mode")).toEqual([{ mode: "claude_usage" }]);
  expect(await calls(page, "set_idle_animation")).toEqual([{ id: 1 }]);
  await page.getByLabel("Active scene").selectOption("Work");
  expect(await calls(page, "set_active_profile")).toEqual([{ profile: "Work" }]);
});

test("a failed power write is visible and leaves the toggle on", async ({ page }) => {
  await page.evaluate(() => { window.failCommand = "set_power"; });
  const power = page.getByRole("switch", { name: "Master power" });
  await power.click();
  await expect(page.getByRole("alert")).toContainText("Test write failed");
  await expect(power).toBeChecked();
});

test("cancelled drags leave the order untouched and failed moves restore it", async ({ page }) => {
  await page.getByRole("button", { name: "Rules" }).click();
  const rules = page.locator(".rule-card[draggable=true]");
  const first = rules.filter({ hasText: "Build" });
  const second = rules.filter({ hasText: "Deploy" });
  await first.dispatchEvent("dragstart");
  const box = (await second.boundingBox())!;
  await second.dispatchEvent("dragover", { clientY: box.y + box.height - 1 });
  await expect(rules.first()).toContainText("Deploy");
  await first.dispatchEvent("dragend");
  await expect(rules.first()).toContainText("Build");
  expect(await calls(page, "reorder_triggers")).toEqual([]);
  await page.evaluate(() => { window.failCommand = "reorder_triggers"; });
  await page.getByRole("button", { name: "Move Build down" }).click();
  await expect(page.getByRole("alert")).toContainText("Test write failed");
  await expect(rules.first()).toContainText("Build");
});

test("new editors get focus and reject empty keyframes and invalid durations", async ({ page }) => {
  await page.getByRole("button", { name: "Rules" }).click();
  await page.getByRole("button", { name: "+ Add rule" }).click();
  await expect(page.getByPlaceholder("rule name…")).toBeFocused();
  await page.getByRole("button", { name: "+ New" }).click();
  const editor = page.locator(".rule-expanded");
  await expect(editor.getByLabel("Name")).toBeFocused();
  await editor.getByLabel("Name").fill("Fade");
  await editor.getByLabel("Effect").selectOption("keyframes");
  const save = editor.getByRole("button", { name: "Save" });
  await expect(save).toBeDisabled();
  await editor.getByRole("button", { name: "+ stop" }).click();
  await expect(save).toBeEnabled();
  await editor.getByLabel("Length (s)").fill("-1");
  await expect(save).toBeDisabled();
});

test("manual and saved controls agree without sharing drafts", async ({ page }) => {
  await page.getByRole("button", { name: "Rules" }).click();
  await page.getByRole("button", { name: "Edit animation" }).click();
  const manual = page.getByRole("group", { name: "Manual control" });
  await manual.getByLabel("Effect").selectOption("dual_progress");
  await manual.getByLabel("Left %").fill("17");
  await manual.getByLabel("Right %").fill("90");
  await manual.getByRole("button", { name: "Apply" }).click();
  expect(await calls(page, "set_manual")).toEqual([
    { spec: expect.objectContaining({ effect: "dual_progress", progress: 0.17, progress2: 0.9 }) },
  ]);
  await expect(page.locator(".rule-expanded").getByLabel("Left %")).toHaveValue("30");
});

test("switching an existing event schedule to idle selects a real animation", async ({ page }) => {
  await page.getByRole("button", { name: "Rules" }).click();
  await page.getByRole("button", { name: "Edit", exact: true }).click();
  await page.getByLabel("Schedule action").selectOption("idle");
  await page.getByRole("button", { name: "Save schedule" }).click();
  expect(await calls(page, "save_schedule")).toEqual([
    { schedule: expect.objectContaining({ id: 1, action: "idle", eventType: null, animationId: 1 }) },
  ]);
});

test("credentials need a nonblank replacement or an explicit disconnect", async ({ page }) => {
  await page.getByRole("button", { name: "Settings" }).click();
  const token = page.getByLabel("Slack");
  const save = page.getByRole("button", { name: "Save", exact: true }).first();
  await token.fill("   ");
  await expect(save).toBeDisabled();
  await token.fill("temporary-test-value");
  await page.getByRole("button", { name: "Overview" }).click();
  await page.getByRole("button", { name: "Settings" }).click();
  await expect(token).toHaveValue("");
  expect(await calls(page, "set_secret")).toEqual([]);
  await page.getByRole("button", { name: "Disconnect" }).first().click();
  expect(await calls(page, "plugin:dialog|message")).toHaveLength(1);
  expect(await calls(page, "set_secret")).toEqual([]);
  await page.evaluate(() => { window.dialogReply = "Ok"; });
  await page.getByRole("button", { name: "Disconnect" }).first().click();
  expect(await calls(page, "set_secret")).toEqual([{ name: "slack_token", value: "" }]);
});
