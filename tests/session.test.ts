// Machines as a library (native/session.ts): commands, snapshots and forks. Skipped unless native/ is built and the Image is there.
import { after, before, test } from 'node:test';
import assert from 'node:assert/strict';
import { existsSync } from 'node:fs';
import { Session } from '../native/session.ts';
import { NATIVE } from '../bench/workloads.ts';
import { haveImage } from './linux.ts';

const skip = !(existsSync(NATIVE) && haveImage()) && 'native/ or build/guest/Image is missing';
let s: Session, start: number;
before(async () => { if (!skip) { s = await Session.boot({ files: [{ path: 'note', data: 'from the host\n' }] }); start = await s.snapshot(0); } });
after(() => s?.end());
const run = async (m: number, command: string) => { const r = await s.exec(m, command); assert.equal(r.status, 'ok', r.out); return [r.code, r.out]; };

test('exec: output, exit code, one shell, awkward commands', { skip }, async () => {
  const m = await s.fork(start);
  assert.deepEqual(await run(m, 'echo $((6*7)); echo err >&2; false'), [1, '42\nerr\n']);
  assert.deepEqual(await run(m, 'ls -d /tmp'), [0, '/tmp\n']);     // no colours
  assert.deepEqual(await run(m, 'cat /note'), [0, 'from the host\n']);
  assert.deepEqual(await run(m, 'cd /tmp; X=5'), [0, '']);
  assert.deepEqual(await run(m, 'pwd; echo $X'), [0, '/tmp\n5\n']);
  assert.deepEqual(await run(m, ''), [0, '']);
  assert.deepEqual(await run(m, `cat <<'E'\n"quotes" 'and' \\ $X \`ls\` é\nE\n`), [0, `"quotes" 'and' \\ $X \`ls\` é\n`]);
  assert.deepEqual(await run(m, 'cat; echo end'), [0, 'end\n']);  // no input to wait for
  assert.deepEqual(await run(m, 'exit 3'), [3, '']);               // ends the shell; the next command gets a new one
  assert.equal((await run(m, 'if'))[0], 2);                        // a syntax error does too
  assert.deepEqual(await run(m, 'pwd'), [0, '/\n']);
  await s.close(m);
});

test('exec: a long command and a long output arrive whole', { skip }, async () => {
  const m = await s.fork(start), text = Array.from({ length: 20_000 }, (_, i) => `${i * 7919}`).join('\n') + '\n';
  assert.deepEqual(await run(m, `cat > /tmp/big <<'E'\n${text}E\nwc -c < /tmp/big`), [0, `${text.length}\n`]);
  assert.deepEqual(await run(m, 'cat /tmp/big'), [0, text]);
  await s.close(m);
});

test('forks: separate, repeatable, and the snapshot does not change', { skip }, async () => {
  const work = ['echo a > /tmp/f; ls /proc | wc -l', 'sleep 3; date +%s; cat /proc/uptime /tmp/f | md5sum', 'gzip -c /bin/busybox | md5sum'];
  const play = async (m: number) => { const out = []; for (const c of work) out.push(await s.exec(m, c)); return { out, hash: await s.hash(m) }; };
  const first = await s.fork(start), base = await s.hash(first), want = await play(first);
  const others = await Promise.all(Array.from({ length: 6 }, () => s.fork(start)));
  await run(others[0], 'echo different > /tmp/f');  // one that goes another way, at the same time as the rest
  const got = await Promise.all(others.slice(1).map(play));
  for (const g of got) assert.deepEqual(g, want);
  assert.deepEqual(await run(others[0], 'cat /tmp/f'), [0, 'different\n']);
  assert.notEqual(await s.hash(others[0]), want.hash);
  // A snapshot in the middle continues like the machine it was taken from, also in a used machine.
  const mid = await s.fork(start);
  await s.exec(mid, work[0]);
  const half = await s.snapshot(mid);
  for (const m of [first, mid, ...others]) await s.close(m);
  const late = await s.fork(half);
  for (const c of work.slice(1)) await s.exec(late, c);
  assert.equal(await s.hash(late), want.hash);
  const again = await s.fork(start);
  assert.equal(await s.hash(again), base);
  for (const m of [late, again]) await s.close(m);
  await s.drop(half);
  await assert.rejects(s.fork(half), /no such snapshot/);
});

test('a command that never ends, and a machine that is switched off', { skip }, async () => {
  const m = await s.fork(start);
  const r = await s.exec(m, 'echo go; while :; do :; done', 20_000_000);
  assert.deepEqual([r.status, r.out], ['timeout', 'go\n']);
  await assert.rejects(s.exec(m, 'echo'), /did not end/);
  await assert.rejects(s.snapshot(m), /did not end/);
  await s.close(m);
  const n = await s.fork(start);
  assert.equal((await s.exec(n, 'poweroff -f')).status, 'halted');
  await s.close(n);
  const o = await s.fork(start), slow = s.exec(o, 'gzip -c /bin/busybox | md5sum');
  await assert.rejects(s.exec(o, 'echo'), /busy/);
  assert.equal((await slow).status, 'ok');
  assert.deepEqual(await run(o, 'echo fine'), [0, 'fine\n']);
  await assert.rejects(s.exec(9999, 'echo'), /no such machine/);
  await s.close(o);
});
