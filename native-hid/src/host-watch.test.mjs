import { test } from "node:test";
import assert from "node:assert/strict";

import { LogitechHidppClient } from "@openmouse/protocol/drivers/logitech/hidpp";

import { watchHostMode } from "./host-watch.mjs";

globalThis.window ??= globalThis;

const PROFILES = 0x12;
const LISTENER = 0x22;
const WIRELESS = 0x05;
const FEATURES = { 0x8100: PROFILES, 0x8110: LISTENER, 0x1d4b: WIRELESS };
const BACK = 0x08;

class FakeMouse {
  collections = [];
  productId = 0xc54d;
  opened = false;
  awake = true;
  mode = "Host";
  listening = false;
  requests = 0;
  listeners = new Set();

  async open() {
    this.opened = true;
  }

  addEventListener(_type, listener) {
    this.listeners.add(listener);
  }

  push(reportId, bytes) {
    const data = new DataView(Uint8Array.from(bytes).buffer);
    for (const listener of this.listeners) listener({ reportId, data });
  }

  async sendReport(_reportId, [slot, feature, call, ...values]) {
    this.requests += 1;
    if (!this.awake) return;
    const reply = this.answer(feature, call & 0xf0, values);
    queueMicrotask(() => this.push(0x11, [slot, feature, call, ...reply]));
  }

  answer(feature, call, values) {
    if (feature === 0x00) return [FEATURES[(values[0] << 8) | values[1]] ?? 0];
    if (feature === LISTENER) {
      if (call === 0x00) return [5];
      if (call === 0x10) this.listening = true;
      return [1, 2, 3, 4, 5];
    }
    if (call === 0x10) this.mode = values[0] === 0x01 ? "Onboard" : "Host";
    return [this.mode === "Onboard" ? 0x01 : 0x02];
  }

  buttons(mask) {
    if (this.mode === "Host" && this.listening) this.push(0x11, [1, LISTENER, 0x00, 0x00, mask]);
  }

  switchOff() {
    this.awake = false;
    this.mode = "Onboard";
    this.listening = false;
  }

  switchOn({ tells = true } = {}) {
    this.awake = true;
    if (tells) this.push(0x11, [1, WIRELESS, 0x00, 1, 1, 1]);
  }

  setByAnotherApp(mode) {
    this.mode = mode;
    this.push(0x11, [1, PROFILES, 0x1b]);
  }
}

async function watch(t, takesOver = true) {
  t.mock.timers.enable({ apis: ["setTimeout"] });
  const mouse = new FakeMouse();
  const client = new LogitechHidppClient(mouse);
  client.resolvedDeviceIndex = 1;
  await client.open();
  const letGo = t.mock.fn();
  const stop = await watchHostMode(client, mouse, takesOver, letGo);
  await client.startButtonListener();
  mouse.requests = 0;
  const pass = async (seconds) => {
    for (let step = 0; step < seconds * 2; step += 1) {
      t.mock.timers.tick(500);
      await new Promise(setImmediate);
    }
  };
  return { mouse, pass, stop, letGo };
}

test("a mouse that was switched off is taken over again when it is back", async (t) => {
  const { mouse, pass } = await watch(t);
  mouse.switchOff();
  await pass(3);
  mouse.switchOn();
  await pass(1);
  assert.deepEqual([mouse.mode, mouse.listening], ["Host", true]);
});

test("a mouse that does not say it is back is found by an unanswered check", async (t) => {
  const { mouse, pass } = await watch(t);
  mouse.switchOff();
  await pass(600);
  assert.equal(mouse.mode, "Onboard");
  mouse.switchOn({ tells: false });
  await pass(10);
  assert.deepEqual([mouse.mode, mouse.listening], ["Host", true]);
});

test("a button held when the mouse went away is let go once it is back", async (t) => {
  const { mouse, pass, letGo } = await watch(t);
  mouse.buttons(BACK);
  mouse.switchOff();
  await pass(3);
  assert.equal(letGo.mock.callCount(), 0);
  mouse.switchOn();
  await pass(1);
  mouse.switchOff();
  mouse.switchOn();
  await pass(1);
  assert.equal(letGo.mock.callCount(), 1);
});

test("a mouse that stayed on Host has its button events started again", async (t) => {
  const { mouse, pass } = await watch(t);
  mouse.listening = false;
  mouse.switchOn();
  await pass(1);
  assert.deepEqual([mouse.mode, mouse.listening], ["Host", true]);
});

test("a mode changed while the mouse is awake is left alone, also after it slept", async (t) => {
  const { mouse, pass } = await watch(t);
  mouse.setByAnotherApp("Onboard");
  await pass(5);
  mouse.switchOff();
  await pass(5);
  mouse.switchOn();
  await pass(900);
  assert.equal(mouse.mode, "Onboard");
  mouse.setByAnotherApp("Host");
  await pass(1);
  assert.equal(mouse.listening, true);
});

test("the default profile never switches the mode but listens again once the mouse is on Host", async (t) => {
  const { mouse, pass } = await watch(t, false);
  mouse.switchOff();
  mouse.switchOn();
  await pass(900);
  assert.deepEqual([mouse.mode, mouse.listening], ["Onboard", false]);
  mouse.setByAnotherApp("Host");
  await pass(1);
  assert.equal(mouse.listening, true);
});

test("the mouse is not read while a button is held or in use, and rarely while idle", async (t) => {
  const { mouse, pass } = await watch(t);
  mouse.buttons(BACK);
  await pass(600);
  mouse.buttons(0);
  for (let click = 0; click < 20; click += 1) {
    await pass(20);
    mouse.buttons(BACK);
    mouse.buttons(0);
  }
  assert.equal(mouse.requests, 0);
  await pass(3600);
  assert.ok(mouse.requests > 0 && mouse.requests <= 12, `${mouse.requests} requests in an idle hour`);
});

test("nothing is sent after the watch was stopped", async (t) => {
  const { mouse, pass, stop } = await watch(t);
  mouse.switchOff();
  mouse.switchOn();
  t.mock.timers.tick(500);
  await stop();
  const sent = mouse.requests;
  await pass(60);
  assert.equal(mouse.requests, sent);
  assert.equal(mouse.mode, "Onboard");
});
