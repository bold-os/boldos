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
