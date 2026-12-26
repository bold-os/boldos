// tests/dashboard.test.mts: the dashboard page script (crates/bold-web/ui/dist/app.js) against a small fake page and a
// fake bold-web. No browser and no network.
import { test } from 'node:test';
import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { runInNewContext } from 'node:vm';

const SCRIPT = readFileSync(new URL('../crates/bold-web/ui/dist/app.js', import.meta.url), 'utf8');

type Listener = (ev: { preventDefault(): void }) => void;

class El {
  tag: string;
  own = '';
  kids: El[] = [];
  parent: El | null = null;
  attrs: Record<string, string> = {};
  on: Record<string, Listener[]> = {};
  hidden = false;
  checked = false;
  disabled = false;
  returnValue = '';
  set: string | null = null;
  constructor(tag: string, text = '') { this.tag = tag; this.own = text; }
  get value(): string { return this.set ?? this.all('option')[0]?.attrs.value ?? ''; }
  set value(v: string) { this.set = v; }
  get textContent(): string { return this.own + this.kids.map((k) => k.textContent).join(''); }
  set textContent(v: string) { this.replaceChildren(); this.own = v; }
  get firstChild(): El | null { return this.kids[0] ?? null; }
  setAttribute(k: string, v: string): void { this.attrs[k] = v; }
  removeAttribute(k: string): void { delete this.attrs[k]; }
  addEventListener(name: string, f: Listener): void { (this.on[name] ??= []).push(f); }
  remove(): void { if (this.parent) this.parent.kids = this.parent.kids.filter((k) => k !== this); this.parent = null; }
  append(...kids: (El | string)[]): void {
    for (const k of kids) {
      const e = typeof k === 'string' ? new El('#text', k) : k;
      e.remove();
      e.parent = this;
      this.kids.push(e);
    }
  }
  replaceChildren(...kids: (El | string)[]): void {
    for (const k of [...this.kids]) k.remove();
    this.own = '';
    this.append(...kids);
  }
  showModal(): void {}
  fire(name: string): void { for (const f of this.on[name] ?? []) f({ preventDefault() {} }); }
  all(tag: string): El[] { return this.kids.flatMap((k) => [...(k.tag === tag ? [k] : []), ...k.all(tag)]); }
}

type Body = { verb: string; args: Record<string, unknown>; plan?: string; passphrase?: string; token?: string };
type Reply = { status?: number; exit?: number; envelope?: object; [k: string]: unknown };
type Server = (path: string, body: Body) => Reply | Promise<Reply>;

const TOKEN = 'a'.repeat(64);
const settle = async (): Promise<void> => { for (let i = 0; i < 20; i++) await new Promise((r) => setImmediate(r)); };
const ok = (data: object = {}, more: object = {}): Reply => ({ exit: 0, envelope: { checks: [], next: [], data, ...more } });
const asks = (run = 'sudo boldos approval ok a_1'): Reply =>
  ({ exit: 3, envelope: { checks: [], next: [], error: 'needs a person', ask_user: { why: 'why', run, where: 'terminal' } } });

// The page, opened at `hash`. `server` answers each call; a sign-in always works unless `server` answers it.
async function open(server: Server, hash = '#claim=' + TOKEN) {
  const main = new El('main');
  const nav = new El('nav');
  nav.hidden = true;
  const logout = new El('button');
  const body = new El('body');
  const calls: Body[] = [];
  const heard: (() => void)[] = [];
  let at = hash;
  const location = {
    pathname: '/',
    get hash() { return at; },
    set hash(h: string) { if (h !== at) { at = h; setImmediate(() => heard.forEach((f) => f())); } },
  };
  const ids: Record<string, El> = { main, nav, logout };
  runInNewContext(SCRIPT, {
    location,
    history: { replaceState: (_s: unknown, _t: string, url: string) => { at = url.slice(url.indexOf('#')); } },
    window: { addEventListener: (_n: string, f: () => void) => heard.push(f) },
    document: {
      body,
      getElementById: (id: string) => ids[id] ?? null,
      createElement: (t: string) => new El(t),
      createTextNode: (t: string) => new El('#text', t),
    },
    fetch: async (path: string, init: { body: string }) => {
      const b = JSON.parse(init.body) as Body;
      calls.push(b);
      let r = await server(path, b);
      if (path === '/api/claim' && r.session === undefined && r.error === undefined) r = { session: 's' + calls.length };
      return { status: r.status ?? 200, json: async () => r };
    },
  });
  await settle();
  const p = {
    main, nav, logout, calls,
    text: () => main.textContent,
    hash: () => at,
    go: async (h: string) => { location.hash = h; await settle(); },
    press: async (label: string, nth = 0) => {
      const b = main.all('button').filter((x) => x.textContent === label)[nth];
      assert.ok(b, `no button "${label}" in: ${main.textContent}`);
      b.fire('click');
      await settle();
    },
    // Type the passphrase in the open dialog.
    approve: async () => {
      const d = body.all('dialog')[0];
      assert.ok(d, 'the passphrase dialog is open');
      d.all('input')[0].value = 'correct horse';
      d.returnValue = 'ok';
      d.fire('close');
      await settle();
    },
  };
  return p;
}

// A reply that the test gives later.
function later(): { reply: Promise<Reply>; give: (r: Reply) => Promise<void> } {
  let done: (r: Reply) => void = () => {};
  const reply = new Promise<Reply>((r) => { done = r; });
  return { reply, give: async (r) => { done(r); await settle(); } };
}

test('when the session is over, each screen leaves the sign-in form in place', async () => {
  for (const hash of ['#/home', '#/setup', '#/services', '#/apps', '#/approvals', '#/update', '#/disks']) {
    let live = true;
    const p = await open(() => (live ? ok() : { status: 401, error: 'sign in first' }));
    await p.go('#/none');
    live = false;
    await p.go(hash);
    assert.match(p.text(), /^Sign in/, hash);
    assert.equal(p.nav.hidden, true, hash);
  }
});

test('a late screen does not replace the one that the person opened after it', async () => {
  const slow = later();
  const p = await open((_p, b) => (b.verb === 'survive' ? slow.reply : ok()));
  await p.go('#/update');
  await slow.give(ok());
  assert.match(p.text(), /^Update/);
});

test('an action that ends after the person left its screen does not bring the screen back', async () => {
  const slow = later();
  const row = { module: 'm', check: 'row.demo', want: 'up', got: 'up', ok: true };
  const p = await open((_p, b) => (b.verb === 'svc.stop' ? slow.reply : ok({}, { checks: [row] })));
  await p.go('#/services');
  await p.press('stop');
  await p.go('#/update');
  await slow.give(ok());
  assert.match(p.text(), /^Update/);
});

test('a late refusal of the old session does not end the new one', async () => {
  const slow = later();
  let live = true;
  let first = true;
  const p = await open((path, b) => (b.verb === 'survive' && first ? (first = false, slow.reply)
    : live || path !== '/api/call' ? ok() : { status: 401, error: 'sign in first' }));
  live = false;
  await p.go('#/update');
  assert.match(p.text(), /^Sign in/);
  live = true;
  p.main.all('form')[0].all('input')[0].value = TOKEN;
  p.main.all('form')[0].fire('submit');
  await settle();
  await p.go('#/update');
  await slow.give({ status: 401, error: 'sign in first' });
  assert.match(p.text(), /^Update/);
});

test('setup asks for a new plan after an answer changes', async () => {
  const slow = later();
  let plans = 0;
  const p = await open((_p, b) => {
    if (b.verb === 'plan') return ++plans === 2 ? slow.reply : ok({ modules: [] }, { plan: 'p_' + plans });
    return ok({ laptop_use: 'portable' });
  });
  await p.go('#/setup');
  const answer = async (nth: number, v: string) => {
    const s = p.main.all('select')[nth];
    s.value = v;
    s.fire('change');
    await settle();
  };
  const laptop = p.main.all('select').findIndex((s) => s.value === 'portable');
  await p.press('Show the plan');
  assert.match(p.text(), /Plan p_1/);
  await answer(laptop, 'stationary');
  assert.doesNotMatch(p.text(), /Plan p_1|Apply/);
  // A plan that arrives for the answers of before is not shown either.
  await p.press('Show the plan');
  await answer(0, 'personal');
  await slow.give(ok({ modules: [] }, { plan: 'p_2' }));
  assert.doesNotMatch(p.text(), /Plan p_2|Apply/);
  await p.press('Show the plan');
  await p.press('Apply (asks for the passphrase)');
  await p.approve();
  const sent = p.calls.find((c) => c.verb === 'setup.apply');
  assert.equal(sent?.plan, 'p_3');
  assert.equal(sent?.args.preset, 'personal');
  assert.equal(sent?.args.laptop_use, 'stationary');
});

test('a one-time link opened in a tab that shows the page signs in and leaves the address bar', async () => {
  const p = await open(() => ok(), '');
  assert.match(p.text(), /^Sign in/);
  await p.go('#claim=' + TOKEN);
  assert.equal(p.calls[0].token, TOKEN);
  assert.equal(p.hash(), '#/home');
  assert.match(p.text(), /^Verified state/);
});

test('a used link says so on the sign-in form, and does not sign out a person who is in', async () => {
  let used = true;
  const p = await open((path) => (path === '/api/claim' && used ? { status: 403, error: 'already used' } : ok()), '');
  await p.go('#claim=' + TOKEN);
  assert.match(p.text(), /^Sign inalready used/);
  used = false;
  await p.go('#claim=' + TOKEN);
  used = true;
  await p.go('#claim=' + TOKEN);
  assert.equal(p.hash(), '#/home');
  assert.match(p.text(), /^Verified state/);
  assert.equal(p.nav.hidden, false);
});

test('home says that it does not know, when the checks or the approvals could not be read', async () => {
  const p = await open((_p, b) => (['verify', 'approval'].includes(b.verb)
    ? { status: 502, exit: 6, error: 'helperd did not answer' } : ok()));
  assert.match(p.text(), /Checks: unknown/);
  assert.doesNotMatch(p.text(), /No red checks|No supervised rows|No approvals wait/);
  const good = await open(() => ok());
  assert.match(good.text(), /No red checks/);
  assert.match(good.text(), /No approvals wait/);
});

test('home and the update screen show what the offered release changes, as text, before an apply', async () => {
  const notes = 'keep: a command stays up\n- Why: <b>not a tag</b>';
  const p = await open((_p, b) => (b.verb === 'update' ? ok({ offered: '0.4.1', notes }) : ok()));
  for (const hash of ['#/home', '#/update']) {
    await p.go(hash);
    assert.match(p.text(), /What 0\.4\.1 changes/, hash);
    assert.deepEqual(p.main.all('pre').filter((e) => e.textContent.includes('keep:')).map((e) => e.textContent), [notes], hash);
    assert.equal(p.main.all('b').length, 0, hash);
  }
  // Nothing offered: no heading.
  const none = await open((_p, b) => (b.verb === 'update' ? ok({ offered: null, notes: null }) : ok()));
  assert.doesNotMatch(none.text(), / changes/);
});

test('an action whose connection is cut shows that no answer came', async () => {
  const p = await open((_p, b) => {
    if (b.verb === 'update.apply') throw new TypeError('Failed to fetch');
    return ok();
  });
  await p.go('#/update');
  await p.press('Apply the update');
  assert.match(p.text(), /the dashboard did not answer/);
});

test('the apps table shows the new state after an action, and keeps the result of each', async () => {
  let installed = false;
  const slow = later();
  const p = await open((_p, b) => {
    if (b.verb === 'app.install' && b.args.app === 'other') return slow.reply;
    if (b.verb === 'app.install') { installed = true; return ok(); }
    if (b.verb === 'app.remove') { installed = false; return ok(); }
    return ok({ apps: [{ id: 'ollama', installed }, { id: 'other', installed: false }] });
  });
  await p.go('#/apps');
  await p.press('install', 1);
  await p.press('install');
  assert.match(p.text(), /ollama.*installed, unknown.*Pull.*Done/);
  // The other action began on the table of before; its failure still shows.
  await slow.give({ exit: 4, error: 'refused for a reason' });
  assert.match(p.text(), /refused for a reason/);
  await p.press('remove');
  await p.approve();
  assert.match(p.text(), /Install Ollama to pull models.*Done/);
});

test('of two redraws that overlap, the newer answer stays on the screen', async () => {
  for (const [hash, verb, press, before, after] of [
    ['#/apps', 'app', 'start', ok({ apps: [{ id: 'x', installed: true, desired: 'old' }] }), ok({ apps: [{ id: 'x', installed: true, desired: 'new' }] })],
    ['#/services', 'verify', 'start', ok({}, { checks: [{ module: 'm', check: 'row.x', want: 'up', got: 'old', ok: true }] }),
      ok({}, { checks: [{ module: 'm', check: 'row.x', want: 'up', got: 'new', ok: true }] })],
  ] as const) {
    const draws: ReturnType<typeof later>[] = [];
    let slow = false;
    const p = await open((_p, b) => {
      if (b.verb !== verb) return ok();
      if (!slow) return before;
      draws.push(later());
      return draws[draws.length - 1].reply;
    });
    await p.go(hash);
    slow = true;
    const [first, second] = [0, 1].map(() => p.main.all('button').filter((x) => x.textContent === press)[0]);
    first.fire('click');
    second.fire('click');
    await settle();
    assert.equal(draws.length, 2, 'two redraws wait');
    await draws[1].give(after);
    await draws[0].give(before);
    assert.match(p.text(), /new/, hash);
    assert.doesNotMatch(p.text(), /old/, hash);
  }
});

test('a sign-out with no answer does not say that the person is signed out', async () => {
  let cut = true;
  const p = await open((path) => {
    if (path === '/api/logout' && cut) throw new TypeError('Failed to fetch');
    return ok();
  });
  p.logout.fire('click');
  await settle();
  assert.match(p.text(), /^Not signed out/);
  assert.equal(p.nav.hidden, false, 'the button is there for another try');
  await p.press('Back');
  assert.doesNotMatch(p.text(), /Not signed out/, 'Back shows the screen that was there');
  cut = false;
  p.logout.fire('click');
  await settle();
  assert.match(p.text(), /Signed out\./);
});

test('of two presses on sign-out, a late cut answer does not hide the sign-in form', async () => {
  const slow = later();
  let n = 0;
  const p = await open((path) => {
    if (path !== '/api/logout') return ok();
    if (n++ === 0) return slow.reply.then(() => { throw new TypeError('Failed to fetch'); });
    return ok();
  });
  p.logout.fire('click');
  p.logout.fire('click');
  await settle();
  await slow.give({});
  assert.match(p.text(), /^Sign in/);
});

test('a service action that fails after another one ended still shows its error', async () => {
  const slow = later();
  const row = (id: string) => ({ module: 'm', check: 'row.' + id, want: 'up', got: 'up', ok: true });
  const p = await open((_p, b) => (b.verb === 'svc.restart' && b.args.row === 'b' ? slow.reply : ok({}, { checks: [row('a'), row('b')] })));
  await p.go('#/services');
  await p.press('restart', 1);
  await p.press('restart');
  await slow.give({ exit: 4, error: 'refused for a reason' });
  assert.match(p.text(), /refused for a reason/);
});

test('the end of one service action does not hide the error of another', async () => {
  const slow = later();
  const row = (id: string) => ({ module: 'm', check: 'row.' + id, want: 'up', got: 'up', ok: true });
  const p = await open((_p, b) => {
    if (b.verb !== 'svc.restart') return ok({}, { checks: [row('a'), row('b')] });
    return b.args.row === 'a' ? slow.reply : { exit: 4, error: 'refused for a reason' };
  });
  await p.go('#/services');
  await p.press('restart');
  await p.press('restart', 1);
  await slow.give(ok());
  assert.match(p.text(), /svc\.restart a\.Done/);
  assert.match(p.text(), /svc\.restart b\..*refused for a reason/);
  await p.press('restart', 1);
  assert.doesNotMatch(p.text(), /Done/, 'a new action clears the results that are there');
});

test('the end of a removal does not hide the error of another app', async () => {
  const slow = later();
  const app = (id: string) => ({ id, installed: true, desired: 'up' });
  const p = await open((_p, b) => {
    if (b.verb === 'app.remove') return slow.reply;
    return b.verb === 'app.start' ? { exit: 4, error: 'refused for a reason' } : ok({ apps: [app('a'), app('b')] });
  });
  await p.go('#/apps');
  await p.press('remove');
  await p.approve();
  await p.press('start', 1);
  await slow.give(ok());
  assert.match(p.text(), /refused for a reason/);
  assert.match(p.text(), /remove a\.Done/);
});

test('an action waits once in the approvals list, and leaves it when it is done', async () => {
  const approved = new Set<unknown>();
  let runs = 0;
  const p = await open((_p, b) => {
    if (b.verb === 'app.install') return approved.has(b.args.app) ? ok() : asks('approval ok a_' + ++runs);
    return ok({ apps: ['one', 'two', 'three'].map((id) => ({ id, installed: false })) });
  });
  await p.go('#/apps');
  for (const nth of [0, 1, 2]) await p.press('install', nth);
  await p.go('#/approvals');
  const waiting = () => p.main.all('li').map((l) => /"app":"(\w+)"/.exec(l.textContent)?.[1]);
  const retry = 'Retry (approved on a terminal)';
  await p.press(retry);
  assert.deepEqual(waiting(), ['one', 'two', 'three']);
  assert.match(p.main.all('li')[0].textContent, /a_4/, 'the command of the newest approval');
  approved.add('one').add('two');
  await p.press(retry);
  assert.deepEqual(waiting(), ['two', 'three']);
  await p.press(retry);
  assert.deepEqual(waiting(), ['three']);
  assert.match(p.text(), /Done/);
});

test('a new Mac opens on the setup screen, one time', async () => {
  const p = await open((_p, b) => (b.verb === 'status' ? ok({ last_change: { state: 'needs_decisions' } }) : ok()));
  assert.equal(p.hash(), '#/setup');
  assert.match(p.text(), /^Setup/);
  await p.go('#/home');
  assert.match(p.text(), /^Verified state/);
});

test('setup without a passphrase shows how to set one, and does not ask for it', async () => {
  let phrase = 'unset';
  const p = await open((_p, b) => (b.verb === 'plan' ? ok({ modules: [] }, { plan: 'p_1' }) : ok({ approval_passphrase: phrase })));
  await p.go('#/setup');
  await p.press('Show the plan');
  await p.press('Apply (asks for the passphrase)');
  await assert.rejects(p.approve(), /dialog is open/);
  assert.match(p.text(), /Not applied.*sudo boldos approval passphrase set/);
  assert.match(p.text(), /Plan p_1/);
  phrase = 'set';
  await p.press('Apply (asks for the passphrase)');
  await p.approve();
  assert.equal(p.calls.find((c) => c.verb === 'setup.apply')?.plan, 'p_1');
});

test('home names each red check above the full list', async () => {
  const checks = [{ module: 'a', check: 'one', want: 'x', got: 'x', ok: true }, { module: 'boot', check: 'two', want: 'on', got: 'off', ok: false }];
  const p = await open((_p, b) => (b.verb === 'verify' ? { ...ok({}, { checks }), exit: 2 } : ok()));
  assert.match(p.text(), /1 red check\(s\).*Needs attention.*two.*Checks.*one/);
  assert.doesNotMatch((await open(() => ok())).text(), /Needs attention/);
});

test('an app that this package cannot install is not offered', async () => {
  const apps = [{ id: 'ollama', name: 'Ollama', installable: true }, { id: 'built', name: 'Built-in', installable: false },
    { id: 'mes', name: 'Mes', installable: false, needs_secret: 'mes-feed' }];
  const p = await open(() => ok({ apps }));
  await p.go('#/setup');
  assert.match(p.text(), /Ollama/);
  assert.doesNotMatch(p.text(), /Built-in/);
  await p.go('#/apps');
  assert.match(p.text(), /Built-in.*not in this package.*Mes.*boldos secret add mes-feed/);
  assert.equal(p.main.all('button').filter((b) => b.textContent === 'install').length, 1);
});

test('an answer changed just after Apply is not sent without its own plan', async () => {
  const slow = later();
  let waits = false;
  const p = await open((_p, b) => (b.verb === 'plan' ? ok({ modules: [] }, { plan: 'p_1' }) : waits && b.verb === 'status' ? slow.reply : ok()));
  await p.go('#/setup');
  await p.press('Show the plan');
  waits = true;
  await p.press('Apply (asks for the passphrase)');
  p.main.all('select')[0].value = 'shared';
  p.main.all('select')[0].fire('change');
  await slow.give(ok());
  await assert.rejects(p.approve(), /dialog is open/);
  assert.equal(p.calls.some((c) => c.verb === 'setup.apply'), false);
});

test('an answer that needs no new plan, changed just after Apply, is sent as the page shows it', async () => {
  const slow = later();
  let waits = false;
  const p = await open((_p, b) => (b.verb === 'plan' ? ok({ modules: [] }, { plan: 'p_1' }) : waits && b.verb === 'status' ? slow.reply : ok()));
  await p.go('#/setup');
  const updates = p.main.all('select').find((s) => s.all('option').some((o) => o.attrs.value === 'apply'))!;
  updates.value = 'apply';
  await p.press('Show the plan');
  waits = true;
  await p.press('Apply (asks for the passphrase)');
  updates.value = 'off';
  await slow.give(ok());
  await p.approve();
  assert.equal(p.calls.find((c) => c.verb === 'setup.apply')?.args.update_auto, 'off');
});
