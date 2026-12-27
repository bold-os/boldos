// The BoldOS dashboard page (docs/parts/web.md). Plain TypeScript, no runtime library.
//
// Rules: the session token lives in this script's memory only (no cookie, no storage) and goes in an
// Authorization header. Every string from helperd, an app, a log or the catalogue is shown with textContent,
// never as HTML. A verb that is in the table but not built yet answers exit 70: every screen shows "not built
// yet" for it and keeps working.

type Json = null | boolean | number | string | Json[] | { [k: string]: Json };
type Obj = { [k: string]: Json };

interface Check { module: string; check: string; want: string; got: string; ok: boolean; detail?: string }
interface AskUser { why: string; run: string; where: string }
interface Envelope {
  ok: boolean; action: string; changed: boolean; job: string | null; plan: string | null;
  checks: Check[]; next: string[]; ask_user: AskUser | null; error: string | null;
  suggestion: string | null; data?: Json;
}
interface Answer { exit: number; envelope?: Envelope; error?: string; suggestion?: string }

let session: string | null = null;
// Counts each change of the screen. A screen that waited for an answer draws only when it is still the present one.
let view = 0;
// Counts each draw of a table that an action draws again on its own screen. Of two that overlap, only the newer one draws.
let draws = 0;
// Approvals this page asked for (exit 3): kept for the retry buttons. `approval` is the helperd view of every one waiting.
const approvals: { verb: string; args: Obj; plan: string | null; run: string; why: string }[] = [];

// ── DOM helpers: text only ───────────────────────────────────────────────────────────────────────
type Child = Node | string | null | undefined | false;
function el(tag: string, attrs: { [k: string]: string } = {}, ...kids: Child[]): HTMLElement {
  const e = document.createElement(tag);
  for (const k of Object.keys(attrs)) e.setAttribute(k, attrs[k]);
  for (const c of kids) {
    if (c === null || c === undefined || c === false) continue;
    e.append(typeof c === "string" ? document.createTextNode(c) : c);
  }
  return e;
}
function button(label: string, onClick: () => void): HTMLElement {
  const b = el("button", { type: "button" }, label);
  b.addEventListener("click", onClick);
  return b;
}
function main(): HTMLElement {
  return document.getElementById("main") as HTMLElement;
}
function show(...kids: Child[]): void {
  const m = main();
  m.replaceChildren();
  for (const k of kids) if (k) m.append(typeof k === "string" ? document.createTextNode(k) : k);
}
function str(v: Json | undefined): string {
  if (v === null || v === undefined) return "";
  return typeof v === "string" ? v : JSON.stringify(v);
}
function obj(v: Json | undefined): Obj {
  return v && typeof v === "object" && !Array.isArray(v) ? v : {};
}
function list(v: Json | undefined): Json[] {
  return Array.isArray(v) ? v : [];
}

// ── the API ──────────────────────────────────────────────────────────────────────────────────────
async function post(path: string, body: Obj): Promise<{ status: number; json: Obj }> {
  const headers: { [k: string]: string } = { "Content-Type": "application/json" };
  const used = session;
  if (used) headers["Authorization"] = "Bearer " + used;
  let r: Response;
  try {
    r = await fetch(path, {
      method: "POST", headers, body: JSON.stringify(body),
      credentials: "omit", cache: "no-store", referrerPolicy: "no-referrer",
    });
  } catch {
    // The connection was cut, as in each update: bold-web restarts.
    return { status: 0, json: { exit: 6, error: "the dashboard did not answer; an action that began can still be running" } };
  }
  let json: Obj = {};
  try { json = obj(await r.json()); } catch { json = { error: "the dashboard answered " + r.status }; }
  if (r.status === 401 && used && used === session) { session = null; route(); }
  return { status: r.status, json };
}

async function call(verb: string, args: Obj = {}, plan: string | null = null, passphrase?: string): Promise<Answer> {
  const body: Obj = { verb, args };
  if (plan) body.plan = plan;
  if (passphrase) body.passphrase = passphrase;
  const { json } = await post("/api/call", body);
  const a: Answer = { exit: typeof json.exit === "number" ? json.exit : 70 };
  if (json.envelope) a.envelope = json.envelope as unknown as Envelope;
  a.error = str(json.error) || a.envelope?.error || undefined;
  a.suggestion = a.envelope?.suggestion || str(json.suggestion) || undefined;
  // One entry for each action: a repeat takes the place of the first, and a success removes it.
  const key = JSON.stringify([verb, args, plan]);
  const i = approvals.findIndex((x) => JSON.stringify([x.verb, x.args, x.plan]) === key);
  if (a.exit === 3 && a.envelope?.ask_user) {
    approvals.splice(i < 0 ? approvals.length : i, 1, { verb, args, plan, run: a.envelope.ask_user.run, why: a.envelope.ask_user.why });
  } else if (a.exit === 0 && i >= 0) approvals.splice(i, 1);
  return a;
}

function notBuilt(a: Answer): boolean {
  return a.exit === 70 && /does not implement/.test(a.error ?? "");
}

const EXIT_NAMES: { [k: number]: string } = {
  0: "ok", 2: "verify failed", 3: "needs a person", 4: "refused", 5: "conflict",
  6: "helper unreachable", 64: "usage", 70: "internal",
};

// The answer of one action, as text.
function result(a: Answer): HTMLElement {
  if (notBuilt(a)) return el("div", { class: "result" }, "Not built yet in this release.");
  const ok = a.exit === 0;
  const box = el("div", { class: "result " + (ok ? "ok" : "bad") },
    el("div", {}, (ok ? "Done" : "Exit " + a.exit + " (" + (EXIT_NAMES[a.exit] ?? "?") + ")")
      + (a.envelope?.changed ? ", changed" : "")),
  );
  if (a.error) box.append(el("div", {}, a.error));
  if (a.suggestion) box.append(el("div", { class: "note" }, "Try: ", el("code", {}, a.suggestion)));
  const ask = a.envelope?.ask_user;
  if (ask) box.append(el("div", {}, ask.why + " ", el("code", {}, ask.run)));
  for (const n of a.envelope?.next ?? []) box.append(el("div", { class: "note" }, "Next: " + n));
  if (a.envelope?.job) box.append(el("div", { class: "note" }, "Job: " + a.envelope.job));
  if (a.envelope && a.envelope.checks.length) box.append(checkTable(a.envelope.checks));
  return box;
}

function checkTable(checks: Check[]): HTMLElement {
  const t = el("table", {}, el("tr", {}, el("th", {}, "Module"), el("th", {}, "Check"),
    el("th", {}, "Want"), el("th", {}, "Got"), el("th", {}, "")));
  for (const c of checks) {
    const info = c.want === "info";
    // An ok line whose got starts with "warn:" needs watching, not action (docs/parts/guard.md, "The disk wear monitor").
    const warn = !info && c.ok && c.got.startsWith("warn:");
    const cls = info ? "info" : warn ? "warn" : c.ok ? "ok" : "bad";
    t.append(el("tr", {}, el("td", {}, c.module), el("td", { class: "mono" }, c.check),
      el("td", {}, c.want), el("td", {}, c.got), el("td", { class: cls }, info ? "info" : warn ? "warn" : !c.ok ? "red" : c.got === "waiting" ? "waiting" : "ok")));
  }
  return t;
}

// ── the passphrase dialog (a hidden input, never window.prompt) ──────────────────────────────────
function askPassphrase(why: string): Promise<string | null> {
  return new Promise((resolve) => {
    const input = el("input", { type: "password", autocomplete: "current-password", required: "" }) as HTMLInputElement;
    const form = el("form", { method: "dialog" },
      el("p", {}, why),
      el("p", { class: "note" }, "The approval passphrase, not your macOS password. helperd checks it."),
      input, el("button", { value: "ok" }, "Approve"), el("button", { value: "cancel", formnovalidate: "" }, "Cancel"));
    const d = el("dialog", {}, form) as HTMLDialogElement;
    document.body.append(d);
    d.addEventListener("close", () => {
      const v = d.returnValue === "ok" ? input.value : null;
      d.remove();
      resolve(v);
    });
    d.showModal();
  });
}

// A Tier 2 action: ask for the passphrase, then call.
async function tier2(verb: string, args: Obj, plan: string | null, why: string): Promise<Answer | null> {
  const p = await askPassphrase(why);
  if (p === null) return null;
  return call(verb, args, plan, p);
}

// ── sign-in ──────────────────────────────────────────────────────────────────────────────────────
async function claim(token: string): Promise<string | null> {
  const r = await post("/api/claim", { token });
  if (typeof r.json.session === "string") { session = r.json.session; return null; }
  return str(r.json.error) || "the link was refused";
}

function signIn(message?: string): void {
  view++;
  (document.getElementById("nav") as HTMLElement).hidden = true;
  const pass = el("input", { type: "password", autocomplete: "current-password", placeholder: "approval passphrase" }) as HTMLInputElement;
  const token = el("input", { type: "text", autocomplete: "off", spellcheck: "false", placeholder: "link token (64 hex)", size: "40" }) as HTMLInputElement;
  const msg = el("p", { class: "note" }, message ?? "");
  const f1 = el("form", {}, pass, el("button", {}, "Sign in"));
  f1.addEventListener("submit", async (ev) => {
    ev.preventDefault();
    const r = await post("/api/login", { passphrase: pass.value });
    pass.value = "";
    if (typeof r.json.session === "string") { session = r.json.session; location.hash = "#/home"; route(); return; }
    msg.textContent = (str(r.json.error) || "sign-in refused") + (r.json.suggestion ? " Try: " + str(r.json.suggestion) : "");
  });
  const f2 = el("form", {}, token, el("button", {}, "Use link"));
  f2.addEventListener("submit", async (ev) => {
    ev.preventDefault();
    const e = await claim(token.value.trim());
    token.value = "";
    if (e) { msg.textContent = e; return; }
    location.hash = "#/home"; route();
  });
  show(el("h1", {}, "Sign in"), msg,
    el("h2", {}, "First time"),
    el("p", {}, "Open the one-time link from the install, or run ", el("code", {}, "boldos dashboard link"),
      " in Terminal on this Mac and open the link it prints. You can also paste its token here."),
    f2,
    el("h2", {}, "With the approval passphrase"), f1,
    el("p", { class: "note" }, "No cookie is set. The session ends when this tab closes or reloads."));
}

// The lifeboat's normal rules and its last resort, each with its own mode, and its last kills (status.lifeboat). The wire
// calls the two "tiers"; this text does not, so they are never read as a risk tier. Empty when it is not installed.
function lifeboatPanel(d: Obj): (HTMLElement | null)[] {
  const lb = obj(d.lifeboat);
  if (lb.installed !== true) return [];
  const mode = (k: string) => str(lb[k]) || "unknown";
  const kills = list(lb.recent_kills);
  const rows = kills.map((k) => {
    const o = obj(k);
    const when = typeof o.ts === "number" ? new Date(o.ts).toLocaleString() : "";
    return el("tr", {}, el("td", {}, when), el("td", {}, str(o.name) || "a process"), el("td", {}, str(o.tier).replace("-", " ")), el("td", {}, str(o.why)));
  });
  return [
    el("h2", {}, "Lifeboat"),
    el("p", {}, "lifeboat: normal " + mode("mode") + " \u00b7 last resort " + mode("last_resort")),
    rows.length
      ? el("table", {}, el("tr", {}, el("th", {}, "When"), el("th", {}, "Process"), el("th", {}, "By"), el("th", {}, "Why")), ...rows)
      : el("p", { class: "note" }, kills.length === 0 && lb.recent_kills !== null && lb.recent_kills !== undefined
        ? "No armed kill in the recent log." : "The kill log is not readable."),
  ];
}

// ── screens ──────────────────────────────────────────────────────────────────────────────────────
// A new Mac opens on Setup, one time: after that the person goes where they want.
let sentToSetup = false;

function noPassphrase(): HTMLElement {
  return el("p", {}, "Set the approval passphrase first. Open Terminal and run ", el("code", {}, "sudo boldos approval passphrase set"),
    ". Terminal asks for your Mac password, then two times for a new passphrase.");
}

async function home(): Promise<void> {
  const at = view;
  show(el("h1", {}, "Verified state"), el("p", {}, "Loading."));
  const [st, ver, surv, upd, apl] = await Promise.all([
    call("status"), call("verify"), call("survive"), call("update"), call("approval"),
  ]);
  if (at !== view) return;
  const d = obj(st.envelope?.data);
  const last = obj(d.last_change);
  const state = str(last.state) || "unknown";
  if (state === "needs_decisions" && !sentToSetup) {
    sentToSetup = true;
    location.hash = "#/setup";
    return;
  }
  const checks = ver.envelope?.checks ?? [];
  const reds = checks.filter((c) => !c.ok && c.want !== "info");
  const red = reds.length;
  const services = checks.filter((c) => c.module === "services" || c.check.startsWith("row.") || c.check.startsWith("session_agent."));
  const others = checks.filter((c) => !services.includes(c));

  const survival = notBuilt(surv)
    ? el("span", { class: "badge" }, "Survival: not run yet")
    : surv.exit === 0
      ? el("span", { class: "badge ok" }, "Survival: " + (str(obj(surv.envelope?.data).summary) || "see report"))
      : el("span", { class: "badge bad" }, "Survival: " + (surv.error ?? "unknown"));

  const waiting = list(obj(apl.envelope?.data).approvals);
  const pending = waiting.length
    ? el("p", {}, waiting.length + " approval(s) wait for a person. ", el("a", { href: "#/approvals" }, "Open approvals"))
    : apl.exit === 0 ? el("p", { class: "note" }, "No approvals wait for a person.") : result(apl);

  show(el("h1", {}, "Verified state"),
    el("div", { class: "row" },
      el("span", { class: "badge" }, "State: " + state),
      el("span", { class: "badge " + (red || ver.exit !== 0 ? "bad" : "ok") },
        red ? red + " red check(s)" : ver.exit === 0 ? "No red checks" : "Checks: unknown"),
      survival),
    st.exit === 0 ? null : result(st),
    str(d.approval_passphrase) === "unset"
      ? noPassphrase()
      : null,
    state === "needs_decisions" ? el("p", {}, "This Mac waits for its setup decisions. ", el("a", { href: "#/setup" }, "Open setup")) : null,
    ...(red ? [el("h2", {}, "Needs attention"), checkTable(reds)] : []),
    ...lifeboatPanel(d),
    el("h2", {}, "Checks"),
    ver.exit === 0 || ver.exit === 2 ? checkTable(others) : result(ver),
    el("h2", {}, "Service verdicts"),
    services.length ? checkTable(services) : el("p", { class: "note" }, ver.envelope ? "No supervised rows report yet." : "Unknown: the checks could not be read."),
    el("h2", {}, "Pending approvals"), pending,
    el("h2", {}, "Update"), notBuilt(upd) ? el("p", { class: "note" }, "Update checks are not built yet in this release.") : result(upd),
    ...releaseNotes(obj(upd.envelope?.data)),
  );
}

async function setup(): Promise<void> {
  const at = view;
  show(el("h1", {}, "Setup"), el("p", {}, "Loading."));
  const [st, apps] = await Promise.all([call("status"), call("app")]);
  if (at !== view) return;
  const d = obj(st.envelope?.data);
  const preset = el("select", {}, el("option", { value: "server" }, "server"), el("option", { value: "shared" }, "shared"), el("option", { value: "personal" }, "personal (my own Mac)")) as HTMLSelectElement;
  const filevault = el("select", {}, el("option", { value: "keep" }, "keep as it is"), el("option", { value: "on" }, "on"), el("option", { value: "off" }, "off")) as HTMLSelectElement;
  // Asked on a MacBook only: status says laptop_use (null on a desktop). The answer is the preference laptop.use.
  const onLaptop = str(d.laptop_use) !== "";
  const laptopUse = el("select", {}, el("option", { value: "stationary" }, "stays plugged in (a server)"), el("option", { value: "portable" }, "travels with me")) as HTMLSelectElement;
  if (str(d.laptop_use) === "stationary") laptopUse.value = "stationary"; else laptopUse.value = "portable";
  const name = el("input", { type: "text", placeholder: "lab", pattern: "[a-z0-9]([a-z0-9-]{0,61}[a-z0-9])?", maxlength: "63" }) as HTMLInputElement;
  if (str(d.preset)) preset.value = str(d.preset);
  // The preference update.auto, off on a new Mac. No choice changes nothing.
  const updates = el("select", {}, el("option", { value: "" }, "no change"), el("option", { value: "apply" }, "yes"), el("option", { value: "off" }, "no")) as HTMLSelectElement;
  const appBoxes: { id: string; box: HTMLInputElement }[] = [];
  const appRow = el("div", { class: "row" });
  for (const a of list(obj(apps.envelope?.data).apps)) {
    const o = obj(a);
    if (o.installable === false && o.installed !== true) continue;
    const box = el("input", { type: "checkbox" }) as HTMLInputElement;
    if (o.installed === true) { box.checked = true; box.disabled = true; }
    appBoxes.push({ id: str(o.id), box });
    appRow.append(el("label", {}, box, str(o.name) || str(o.id)));
  }
  const out = el("div", {});
  let planId: string | null = null;

  const planBtn = button("Show the plan", async () => {
    out.replaceChildren(el("p", {}, "Planning."));
    const asked = preset.value + " " + laptopUse.value;
    const p = await call("plan", onLaptop ? { preset: preset.value, laptop_use: laptopUse.value } : { preset: preset.value });
    if (asked !== preset.value + " " + laptopUse.value) return;
    planId = p.envelope?.plan ?? null;
    const mods = list(obj(p.envelope?.data).modules);
    const lines: HTMLElement[] = [];
    let needYou = 0;
    for (const m of mods) {
      const mo = obj(m);
      // A module with state needs_human is verify-only: BoldOS never applies it. The person does it.
      const human = str(mo.state) === "needs_human";
      for (const c of list(mo.changes)) {
        const co = obj(c);
        const base = str(mo.name) + ": " + str(co.check) + " is " + str(co.got);
        if (human) {
          needYou++;
          lines.push(el("li", { class: "needs-human" }, base + ", but it must be " + str(co.want) + ". BoldOS does not change this. You do it, then run Verify."));
        } else {
          lines.push(el("li", {}, base + ", will be " + str(co.want)));
        }
      }
    }
    out.replaceChildren(p.exit === 0 ? el("div", {},
      el("p", {}, lines.length ? "The plan:" : "Nothing to change for this preset."),
      el("ul", {}, ...lines),
      needYou ? el("p", { class: "note" }, needYou + " step(s) need you. The plan leaves them out, and Verify stays red until you do them.") : null,
      planId ? el("p", { class: "note" }, "Plan " + planId) : null,
      applyBtn, refused) : result(p));
  });

  const refused = el("div", {});
  const applyBtn = button("Apply (asks for the passphrase)", async () => {
    refused.replaceChildren();
    // The answers can change during the wait below. A change that needs a new plan ends this; the others are read after it.
    const plan = planId;
    // The passphrase that the dialog asks for must exist. The person can set it in Terminal while this page is open.
    applyBtn.setAttribute("disabled", "");
    const now = await call("status");
    applyBtn.removeAttribute("disabled");
    if (at !== view || plan !== planId) return;
    if (str(obj(now.envelope?.data).approval_passphrase) === "unset") {
      refused.replaceChildren(el("div", { class: "result bad" }, el("div", {}, "Not applied."), noPassphrase(),
        el("p", {}, "Then press Apply again.")));
      return;
    }
    const args: Obj = { preset: preset.value, filevault: filevault.value };
    if (name.value) args.name = name.value;
    if (onLaptop) args.laptop_use = laptopUse.value;
    if (updates.value) args.update_auto = updates.value;
    const a = await tier2("setup.apply", args, plan, "Setup changes macOS settings on this Mac.");
    if (!a) return;
    out.replaceChildren(result(a));
    if (a.exit !== 0) return;
    out.append(el("p", {}, "To tell Claude Code and Codex on this Mac about BoldOS, run this in Terminal: ", el("code", {}, "boldos skill install")));
    for (const { id, box } of appBoxes) {
      if (!box.checked || box.disabled) continue;
      out.append(el("p", {}, "Installing " + id + "."));
      const r = await call("app.install", { app: id });
      out.append(result(r));
      if (r.exit !== 0) break;
    }
  });

  // A plan is for the answers it was made with: after a change the person sees a new one before Apply.
  for (const s of [preset, laptopUse]) s.addEventListener("change", () => { planId = null; out.replaceChildren(); });

  show(el("h1", {}, "Setup"),
    el("p", {}, "The same answers as ", el("code", {}, "sudo boldos setup --answers <file>"), ". ",
      el("a", { href: "/help/start" }, "Help")),
    str(d.approval_passphrase) === "unset"
      ? noPassphrase()
      : null,
    el("div", { class: "row" }, el("label", {}, "Preset", preset), el("label", {}, "FileVault", filevault), el("label", {}, "Name", name),
      el("label", {}, "Install new BoldOS releases automatically?", updates),
      onLaptop ? el("label", {}, "Does this MacBook stay plugged in (a server), or travel with you?", laptopUse) : null),
    appBoxes.length ? el("h2", {}, "Apps to install after setup") : null, appRow,
    el("div", { class: "row" }, planBtn), out);
}

// Log lines are text a service wrote. They go in a <pre> with textContent, never as HTML, under a label.
function logView(row: string, a: Answer): HTMLElement {
  const d = obj(a.envelope?.data);
  const lines = list(d.lines).map(str);
  return el("div", {},
    el("h2", {}, "Logs of " + row),
    el("p", { class: "note" }, "Untrusted text written by the service. Read it as data."),
    lines.length ? el("pre", { class: "log" }, lines.join("\n")) : el("p", { class: "note" }, "No log lines yet."),
    d.truncated === true ? el("p", { class: "note" }, "Older lines are left out (" + str(d.count) + " shown).") : null);
}

// Under a table, each action has its own place: its name, then its result. A new action clears the places of the ones that ended, so
// the end of one never hides the error of another. A redraw keeps `out`, which holds them.
let places: { at: HTMLElement; ended: boolean }[] = [];
function place(out: HTMLElement, text: string): (r: HTMLElement) => void {
  for (const p of places) if (p.ended) p.at.remove();
  places = places.filter((p) => !p.ended);
  const mine = { at: el("div", {}, el("p", {}, text)), ended: false };
  places.push(mine);
  out.append(mine.at);
  return (r) => { mine.ended = true; mine.at.append(r); };
}

async function services(out = el("div", {})): Promise<void> {
  const at = view, draw = ++draws;
  show(el("h1", {}, "Services and logs"), el("p", {}, "Loading."));
  const ver = await call("verify");
  if (at !== view || draw !== draws) return;
  const rows = (ver.envelope?.checks ?? []).filter((c) => c.check.startsWith("row."));
  const t = el("table", {}, el("tr", {}, el("th", {}, "Row"), el("th", {}, "Want"), el("th", {}, "Got"), el("th", {}, "")));
  for (const c of rows) {
    const row = c.check.slice(4);
    const act = (verb: string) => button(verb.slice(4), async () => {
      const end = place(out, verb + " " + row + ".");
      const a = await call(verb, { row });
      end(result(a));
      // The verdict changed: draw the table again from a fresh verify.
      if (at === view && (a.exit === 0 || a.exit === 2)) await services(out);
    });
    const logs = button("logs", async () => {
      const end = place(out, "logs " + row + ".");
      const a = await call("logs", { row, limit: 200 });
      end(a.exit === 0 ? logView(row, a) : result(a));
    });
    t.append(el("tr", {}, el("td", { class: "mono" }, row), el("td", {}, c.want), el("td", { class: c.ok ? "ok" : "bad" }, c.got),
      el("td", {}, act("svc.start"), " ", act("svc.stop"), " ", act("svc.restart"), " ", logs)));
  }
  show(el("h1", {}, "Services and logs"),
    ver.exit === 0 || ver.exit === 2 ? (rows.length ? t : el("p", { class: "note" }, "No supervised rows yet. Install an app first.")) : result(ver),
    out);
}

async function appsScreen(out = el("div", {})): Promise<void> {
  const at = view, draw = ++draws;
  show(el("h1", {}, "Apps and models"), el("p", {}, "Loading."));
  const al = await call("app");
  if (at !== view || draw !== draws) return;
  // The state of an app changed: draw the table again.
  const done = async (end: (r: HTMLElement) => void, r: Answer) => {
    end(result(r));
    if (at === view && (r.exit === 0 || r.exit === 2)) await appsScreen(out);
  };
  const t = el("table", {}, el("tr", {}, el("th", {}, "App"), el("th", {}, "Summary"), el("th", {}, "Trust"),
    el("th", {}, "State"), el("th", {}, "")));
  let ollama = false;
  for (const a of list(obj(al.envelope?.data).apps)) {
    const o = obj(a);
    const id = str(o.id);
    const installed = o.installed === true;
    if (id === "ollama" && installed) ollama = true;
    const run = (verb: string, label: string) => button(label, async () => {
      const end = place(out, label + " " + id + ".");
      await done(end, await call(verb, { app: id }));
    });
    const purge = el("input", { type: "checkbox" }) as HTMLInputElement;
    const remove = button("remove", async () => {
      const args: Obj = { app: id };
      if (purge.checked) args.purge = true;
      const end = place(out, "remove " + id + ".");
      const r = await tier2("app.remove", args, null, "Remove " + id + (purge.checked ? " and delete its data" : "") + ".");
      if (r) await done(end, r); else end(el("p", { class: "note" }, "Not done: you closed the question."));
    });
    const acts = installed
      ? el("td", {}, run("app.start", "start"), " ", run("app.stop", "stop"), " ", remove, " ", el("label", {}, purge, "purge data"))
      : str(o.needs_secret) ? el("td", { class: "note" }, "needs a secret: ", el("code", {}, "boldos secret add " + str(o.needs_secret)))
      : o.installable === false ? el("td", { class: "note" }, str(o.why_not) || "not in this package") : el("td", {}, run("app.install", "install"));
    const trust = str(o.tier) === "verified" ? "verified" : "community, untested";
    t.append(el("tr", {}, el("td", {}, str(o.name) || id), el("td", {}, str(o.summary)), el("td", {}, trust),
      el("td", {}, installed ? "installed, " + (str(o.desired) || "unknown") : "not installed"), acts));
  }
  const model = el("input", { type: "text", placeholder: "llama3.2:1b", pattern: "[a-z0-9._-]+(:[a-z0-9._-]+)?", maxlength: "96" }) as HTMLInputElement;
  const pull = el("form", {}, el("label", {}, "Model", model), el("button", {}, "Pull"));
  pull.addEventListener("submit", async (ev) => {
    ev.preventDefault();
    const end = place(out, "Pulling " + model.value + ". This can take a long time.");
    end(result(await call("model.pull", { model: model.value })));
  });
  show(el("h1", {}, "Apps and models"),
    al.exit === 0 ? t : result(al),
    el("h2", {}, "Models (Ollama)"),
    ollama ? pull : el("p", { class: "note" }, "Install Ollama to pull models."),
    out);
}

async function approvalsScreen(out = el("div", {})): Promise<void> {
  const at = view, draw = ++draws;
  show(el("h1", {}, "Approvals"), el("p", {}, "Loading."));
  const al = await call("approval");
  if (at !== view || draw !== draws) return;
  // The list can be another one after a retry: draw it again.
  const done = async (r: Answer) => {
    out.replaceChildren(result(r));
    if (at === view) await approvalsScreen(out);
  };
  const waiting = list(obj(al.envelope?.data).approvals).map((x) => {
    const a = obj(x);
    return el("li", {},
      str(a.verb) + " " + str(a.args) + " (" + str(a.state) + ", expires " + str(a.expires) + "): ",
      el("code", {}, str(a.run)));
  });
  const items = approvals.map((a) => el("li", {},
    a.verb + " " + JSON.stringify(a.args) + ": " + a.why + " ",
    el("code", {}, a.run), " ",
    button("Retry with the passphrase", async () => {
      const r = await tier2(a.verb, a.args, a.plan, "Approve " + a.verb + ".");
      if (r) await done(r);
    }),
    " ",
    button("Retry (approved on a terminal)", async () => {
      await done(await call(a.verb, a.args, a.plan));
    })));
  show(el("h1", {}, "Approvals"),
    el("p", {}, "A Tier 2 action needs a person. Type the approval passphrase here, or run the ",
      el("code", {}, "sudo boldos approval ok <id>"), " it shows in Terminal on this Mac and retry. ",
      el("a", { href: "/help/approvals" }, "Help")),
    el("h2", {}, "Waiting for a person"),
    al.exit !== 0 ? result(al)
      : waiting.length ? el("ul", {}, ...waiting) : el("p", { class: "note" }, "No approvals wait for a person."),
    el("h2", {}, "Asked for on this page"),
    items.length ? el("ul", {}, ...items) : el("p", { class: "note" }, "No approvals asked for on this page."),
    out);
}

// ── Apple's sign-in pop-up (docs/parts/signin.md) ────────────────────────────────────────────────────────────
// Each answer is for the one pop-up shown, with the passphrase typed for it. The code is on the page for a minute, once.
const CODE_SHOWN_MS = 60000;

async function appleScreen(): Promise<void> {
  const title = el("h1", {}, "Apple sign-in");
  show(title, el("p", {}, "Loading."));
  const a = await call("apple.signin");
  const d = obj(a.envelope?.data);
  const again = button("Look again", () => { void appleScreen(); });
  const note = el("p", { class: "note" }, "BoldOS sees a pop-up on this Mac's own screen only, not one inside a VM.");
  if (a.exit !== 0 || str(d.state) !== "one") {
    show(title, a.exit !== 0 ? result(a) : el("p", {}, "No Apple sign-in pop-up is on this Mac's screen."), again, note);
    return;
  }
  const out = el("div", {});
  const answer = async (verb: string, why: string): Promise<void> => {
    const r = await tier2(verb, { popup: str(d.popup) }, null, why);
    if (!r) return;
    buttons.remove();
    out.replaceChildren(appleAnswer(r));
  };
  const buttons = el("div", { class: "row" },
    button("Don't Allow", () => { void answer("apple.signin.deny", "Refuse this sign-in."); }),
    button("Allow", () => { void answer("apple.signin.allow", "Let this sign-in go on. Do it only if you are signing in there now."); }));
  show(title, el("p", {}, "A sign-in waits for your answer on " + str(d.where) + ". Apple says:"),
    el("blockquote", {}, ...list(d.texts).map((t) => el("p", {}, str(t)))),
    el("p", {}, "Allow it only if you are signing in there now."), buttons, out, again, note);
}

function appleAnswer(r: Answer): HTMLElement {
  const d = obj(r.envelope?.data);
  const digits = str(d.digits);
  if (r.exit !== 0) return result(r);
  if (!digits) return el("div", { class: "result ok" }, "Refused. The pop-up closed.");
  const code = el("strong", { class: "mono" }, digits.slice(0, 3) + " " + digits.slice(3));
  const box = el("div", { class: "result ok" }, el("p", {}, "Allowed. Type this code on the other device: ", code),
    d.window_closed === true ? null : el("p", { class: "note" }, "Apple's code window is still open on the Mac: press Done there."));
  window.setTimeout(() => box.replaceChildren("Allowed. The code was shown once and is gone from this page."), CODE_SHOWN_MS);
  return box;
}

// What the offered release changes: the feed's words, as text only (docs/parts/update.md, "Release notes").
function releaseNotes(data: Obj): HTMLElement[] {
  if (!str(data.notes)) return [];
  return [el("h3", {}, "What " + str(data.offered) + " changes"), el("pre", {}, str(data.notes))];
}

async function update(): Promise<void> {
  const at = view;
  show(el("h1", {}, "Update"), el("p", {}, "Loading."));
  const u = await call("update");
  if (at !== view) return;
  const out = el("div", {});
  if (notBuilt(u)) {
    show(el("h1", {}, "Update"), el("p", { class: "note" }, "Update checks are not built yet in this release."));
    return;
  }
  show(el("h1", {}, "Update"), result(u),
    ...releaseNotes(obj(u.envelope?.data)),
    u.envelope?.data !== undefined ? el("pre", {}, JSON.stringify(u.envelope.data, (k, v) => (k === "notes" ? undefined : v), 2)) : null,
    el("div", { class: "row" },
      button("Apply the update", async () => { out.replaceChildren(result(await call("update.apply"))); }),
      button("Roll back", async () => { out.replaceChildren(result(await call("update.rollback"))); })),
    out);
}

// ── disks (docs/parts/guard.md): the supervisor's per-disk ledger and SMART reading, from `status` ────
function num(v: Json | undefined): number | null {
  return typeof v === "number" && isFinite(v) ? v : null;
}
function bytes(v: Json | undefined): string {
  const n = num(v);
  if (n === null) return "unknown";
  if (n >= 1e12) return (n / 1e12).toFixed(2) + " TB";
  if (n >= 1e9) return (n / 1e9).toFixed(1) + " GB";
  return (n / 1e6).toFixed(0) + " MB";
}
function rateText(v: Json | undefined): string {
  const r = obj(v);
  const n = num(r.bytesPerDay);
  if (n === null) return "not enough data yet";
  return bytes(n) + " per day" + (r.partial === true ? " (the ledger is younger than the window)" : "");
}
function factTable(rows: [string, string, string?][]): HTMLElement {
  const t = el("table", {});
  for (const [k, v, cls] of rows) t.append(el("tr", {}, el("th", {}, k), el("td", cls ? { class: cls } : {}, v)));
  return t;
}

function diskSection(d: Obj): HTMLElement {
  const w = obj(d.wear);
  const has = d.wear !== null && d.wear !== undefined;
  const pct = num(w.percentUsed);
  const spare = num(w.availableSpare);
  const thr = num(w.availableSpareThreshold);
  const media = num(w.mediaErrors);
  const rising = d.mediaErrorsRising === true;
  const p = obj(d.projection);
  const years = num(p.years);
  const note = str(d.wearNote);
  const rows: [string, string, string?][] = [
    ["Where", [str(d.location), str(d.bus), str(d.bsd)].filter((x) => x).join(", ") + (d.attached === true ? "" : " (not attached now)")],
    ["Size", bytes(d.sizeBytes)],
    ["Written today (UTC)", bytes(d.writtenTodayBytes)],
    ["Write rate, 7 days", rateText(d.rate7)],
    ["Write rate, 30 days", rateText(d.rate30)],
    ["Written since boot", bytes(d.sinceBootWrittenBytes) + (num(d.rateSinceBoot) !== null ? ", " + bytes(d.rateSinceBoot) + " per day" : "")],
  ];
  if (!has) {
    rows.push(["Wear", note || "wear: unknown, no SMART", "info"]);
  } else {
    rows.push(
      ["Lifetime written (SMART)", bytes(w.lifetimeWrittenBytes)],
      ["Rated life used", pct === null ? note || "unknown" : pct + " %", pct !== null && pct >= 80 ? "warn" : undefined],
      ["Available spare", spare === null ? "unknown" : spare + " %" + (thr === null ? "" : " (threshold " + thr + " %)"),
        spare !== null && thr !== null && spare < thr ? "warn" : undefined],
      ["Media errors", media === null ? "unknown" : media + (rising ? ", rising" : ""), media !== null && media > 0 && rising ? "warn" : undefined],
      ["Temperature", num(w.temperatureC) === null ? "unknown" : num(w.temperatureC) + " °C"],
      ["Power-on hours", num(w.powerOnHours) === null ? "unknown" : String(num(w.powerOnHours))],
      ["SMART status", str(w.smartStatus) || "unknown", w.critical === true ? "bad" : undefined],
      ["Read by", str(w.source) + (num(w.atMs) !== null ? " at " + new Date(num(w.atMs) as number).toISOString() : "")],
      ["Life left (estimate)", years === null ? "not projected yet" : years.toFixed(1) + " years (range " + (num(p.low) ?? 0).toFixed(1) + " to " + (num(p.high) ?? 0).toFixed(1) + ")"],
    );
  }
  const days = list(d.days).map(obj);
  const dayTable = el("table", {}, el("tr", {}, el("th", {}, "Day (UTC)"), el("th", {}, "Written"), el("th", {}, "Read")));
  for (const x of days) dayTable.append(el("tr", {}, el("td", { class: "mono" }, str(x.day)), el("td", {}, bytes(x.writtenBytes)), el("td", {}, bytes(x.readBytes))));
  return el("section", {},
    el("h2", {}, str(d.name) || "Disk"),
    factTable(rows),
    str(p.method) ? el("p", { class: "note" }, "How the estimate is made: " + str(p.method)) : null,
    days.length ? dayTable : null);
}

async function disksScreen(): Promise<void> {
  const at = view;
  show(el("h1", {}, "Disks"), el("p", {}, "Loading."));
  const st = await call("status");
  if (at !== view) return;
  if (st.exit !== 0) { show(el("h1", {}, "Disks"), result(st)); return; }
  const dk = obj(obj(st.envelope?.data).disks);
  const disks = list(dk.disks).map(obj);
  const ledger = obj(dk.ledger);
  const intro = el("p", { class: "note" },
    "Bytes come from each disk's own counters (ioreg), read every minute; wear comes from the disk's SMART health log " +
    "(diskutil, or smartctl when it is installed), read at most once an hour. No filesystem is walked.");
  if (!disks.length) {
    show(el("h1", {}, "Disks"), intro,
      el("p", {}, "No disk sample yet. The supervisor samples the disks each minute; its status is missing or older than 60 s."));
    return;
  }
  show(el("h1", {}, "Disks"), intro, ...disks.map(diskSection),
    str(ledger.error) ? el("p", { class: "note" }, "The ledger was not saved: " + str(ledger.error)) : null);
}

// ── the router ───────────────────────────────────────────────────────────────────────────────────
const SCREENS: { [k: string]: () => void | Promise<void> } = {
  "#/home": home, "#/setup": setup, "#/services": services, "#/apps": appsScreen,
  "#/approvals": approvalsScreen, "#/apple": appleScreen, "#/update": update, "#/disks": disksScreen,
};

function route(): void {
  if (!session) { signIn(); return; }
  (document.getElementById("nav") as HTMLElement).hidden = false;
  const at = ++view;
  const screen = SCREENS[location.hash] ?? home;
  Promise.resolve(screen()).catch((e: unknown) => at === view && show(el("h1", {}, "Error"), el("p", {}, String(e))));
}

async function start(): Promise<void> {
  document.getElementById("logout")?.addEventListener("click", async () => {
    const was = session;
    const r = await post("/api/logout", {});
    // Over already (401), or another press ended it: the sign-in form is there.
    if (session !== was) return;
    // The server can still have the session, so this page keeps it too, for another try.
    if (r.status !== 200) {
      view++;
      show(el("h1", {}, "Not signed out"), el("p", {}, "The dashboard did not confirm it, so your session can still be open. Press Sign out again in a moment."), button("Back", route));
      return;
    }
    session = null;
    signIn("Signed out.");
  });
  window.addEventListener("hashchange", () => void enter());
  await enter();
}

// The page opened, or its hash changed.
async function enter(): Promise<void> {
  // A one-time link: #claim=<token>. Take it out of the address bar and history at once, then spend it.
  const m = /^#claim=([0-9a-f]{64})$/.exec(location.hash);
  if (m) {
    history.replaceState(null, "", location.pathname + "#/home");
    const e = await claim(m[1]);
    if (e && !session) { signIn(e); return; }
  }
  route();
}

void start();
