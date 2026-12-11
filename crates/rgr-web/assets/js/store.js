// Minimal fine-grained Signals (~70 lines) + reactive application store.

let currentObserver = null;
let batchDepth = 0;
const pendingEffects = new Set();

function flushEffects() {
  if (batchDepth > 0) return;
  while (pendingEffects.size > 0) {
    const queue = Array.from(pendingEffects);
    pendingEffects.clear();
    for (const run of queue) run();
  }
}

export function batch(fn) {
  batchDepth += 1;
  try {
    return fn();
  } finally {
    batchDepth -= 1;
    flushEffects();
  }
}

export function signal(initial) {
  let val = initial;
  const subs = new Set();
  return {
    get value() {
      if (currentObserver) {
        subs.add(currentObserver);
        currentObserver.deps.add(subs);
      }
      return val;
    },
    set value(next) {
      if (Object.is(val, next)) return;
      val = next;
      for (const obs of Array.from(subs)) {
        pendingEffects.add(obs.run);
      }
      flushEffects();
    },
    peek() {
      return val;
    },
  };
}

export function effect(fn) {
  const observer = {
    deps: new Set(),
    run() {
      cleanup();
      const prev = currentObserver;
      currentObserver = observer;
      try {
        fn();
      } finally {
        currentObserver = prev;
      }
    },
  };

  function cleanup() {
    for (const dep of observer.deps) dep.delete(observer);
    observer.deps.clear();
  }

  observer.run();
  return () => {
    cleanup();
    pendingEffects.delete(observer.run);
  };
}

export function computed(fn) {
  const out = signal(undefined);
  effect(() => {
    out.value = fn();
  });
  return {
    get value() {
      return out.value;
    },
    peek() {
      return out.peek();
    },
  };
}

// Application-wide reactive state
export const store = {
  connState: signal("connecting"), // connecting | open | reconnecting | error
  status: signal({
    model: "deepseek-flash",
    provider: "deepseek",
    bootCount: 1,
    configured: true,
    cwd: ".",
    promptTokens: 0,
    estimatedTokens: 0,
    contextWindow: 1_000_000,
    usagePercent: 0,
    cacheHitTokens: 0,
    gitBranch: null,
  }),
  sessions: signal([]), // [{ id, title, updatedAt, messageCount }]
  activeSessionId: signal(null),
  streaming: signal(false),
  hasMessages: signal(false),
  slots: signal({
    header: [],
    sidebar: [],
    sidebar_footer: [],
    composer_top: [],
  }),
  apps: signal([]), // [{ id, title, subtitle, icon, order, badge, badgeTone }]
  inspector: signal({
    open: false,
    expanded: false,
    title: "Inspector",
    subtitle: "",
    appId: null,
    html: "",
  }),
  pluginErrors: signal([]),
};
