// Cell realm. `tools.<connector>.<fn>(args)` sends JSON to the host, which
// checks policy, records the call and runs the connector in its own realm.
// When a leased hand is attached, `tools.hand.<name>(args)` forwards to the
// hand's HTTP tool endpoint in the host without exposing the hand token to JS.
// A cell that replaces anything here only changes what it sees itself.
(() => {
  const { host, sleep, context } = globalThis.__common;
  const connectors = globalThis.__connectors;
  const hasHand = Boolean(globalThis.__has_hand);
  delete globalThis.__common;
  delete globalThis.__connectors;
  delete globalThis.__has_hand;

  const tools = Object.create(null);
  for (const [name, functions] of Object.entries(connectors)) {
    const namespace = Object.create(null);
    for (const fn of functions) {
      namespace[fn] = async (args = {}) => {
        const json = JSON.stringify(args);
        if (json === undefined) throw new TypeError(`${name}.${fn} args must be JSON-serializable`);
        return JSON.parse(await host.invoke(`${name}.${fn}`, json));
      };
    }
    tools[name] = Object.freeze(namespace);
  }
  if (hasHand) {
    tools.hand = new Proxy(Object.create(null), {
      get(_target, prop) {
        // Not tools: `then` (await) and `toJSON` (logging, JSON.stringify).
        if (typeof prop !== "string" || prop === "then" || prop === "toJSON") return undefined;
        return async (args = {}) => {
          const json = JSON.stringify(args);
          if (json === undefined) throw new TypeError(`hand.${prop} args must be JSON-serializable`);
          return JSON.parse(await host.invoke(`hand.${prop}`, json));
        };
      },
    });
  }
  globalThis.tools = Object.freeze(tools);
  globalThis.context = context;
  globalThis.sleep = sleep;
})();
