const ONBOARD_PROFILES = 0x8100;
const WIRELESS_DEVICE_STATUS = 0x1d4b;
const SET_MODE = 0x10;
const GET_MODE = 0x20;
const ONBOARD = 0x01;
const SHORT_REPORT_ID = 0x10;
const LINK_REPORT = 0x41;
const LINK_LOST = 0x40;

const SETTLE_MS = 500;
const AWAY_MS = 5000;
const QUIET_MS = 30000;
const MAX_QUIET_MS = 600000;
const READ_TIMEOUT_MS = 3000;

export async function watchHostMode(client, device, takesOver, letGo) {
  const profiles = (await client.getFeature(ONBOARD_PROFILES)).index;
  const wireless = (await client.getFeature(WIRELESS_DEVICE_STATUS)).index;
  if (!profiles) return async () => undefined;

  let timer;
  let running = Promise.resolve();
  let stopped = false;
  let held = 0;
  let lost = false;
  let released = false;
  let quiet = QUIET_MS;

  const cancel = () => {
    clearTimeout(timer);
    timer = undefined;
  };
  const schedule = (ms) => {
    cancel();
    if (stopped) return;
    timer = setTimeout(() => {
      timer = undefined;
      running = running.then(check);
    }, ms);
  };

  async function check() {
    if (stopped || held) return;
    let next = AWAY_MS;
    try {
      const reply = await client.requestWithOptions(profiles, GET_MODE, [], { timeoutMs: READ_TIMEOUT_MS });
      const onboard = reply[3] === ONBOARD;
      released = onboard && (released || !lost);
      if (!stopped && lost && (!onboard || (takesOver && !released))) {
        lost = false;
        if (onboard) await client.setOnboardMode("Host");
        if (!stopped) await client.startButtonListener();
        quiet = QUIET_MS;
      }
      next = quiet = Math.min(quiet * 2, MAX_QUIET_MS);
    } catch {
      lost = true;
    }
    if (!held && timer === undefined) schedule(next);
  }

  client.onButtonChange((mask) => {
    held = mask;
    lost = false;
    released = false;
    quiet = QUIET_MS;
    if (held) cancel();
    else schedule(quiet);
  });

  device.addEventListener("inputreport", ({ reportId, data }) => {
    const [slot, feature, call, info] = new Uint8Array(data.buffer, data.byteOffset, data.byteLength);
    if (slot !== client.deviceIndex) return;
    const woke = wireless !== 0 && feature === wireless && call === 0;
    const link = reportId === SHORT_REPORT_ID && feature === LINK_REPORT;
    if (woke || (link && info & LINK_LOST)) {
      lost = true;
      if (held) letGo();
      held = 0;
    }
    const modeSet = feature === profiles && call > SET_MODE && call < GET_MODE;
    if (modeSet || (lost && (woke || link))) schedule(SETTLE_MS);
  });

  schedule(quiet);
  return () => {
    stopped = true;
    cancel();
    return running;
  };
}
