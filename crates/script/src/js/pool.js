export function pool(concurrency, source, worker, {wake} = {}) {
  if (!Number.isInteger(concurrency) || concurrency < 1) throw new RangeError("concurrency must be positive");
  if (wake !== undefined && typeof wake !== "function") throw new TypeError("pool wake must be a function");
  if (worker === undefined && Array.isArray(source)) {
    const tasks = Array.from(source);
    for (let index = 0; index < tasks.length; index++) {
      if (typeof tasks[index] !== "function") throw new TypeError(`pool task at index ${index} must be a function`);
    }
    return schedule(concurrency, tasks, task => task(), wake);
  }
  if (typeof worker !== "function") throw new TypeError("pool expects a worker function or an array of tasks");
  if (typeof source !== "function" && !(source instanceof Map)) source = [...source];
  return schedule(concurrency, source, worker, wake);
}

function checkKey(key) {
  if (typeof key !== "string" && typeof key !== "number") throw new TypeError("pool keys must be strings or numbers");
}

function batch(entries, running) {
  const waiting = [];
  for (const entry of entries) {
    if (!Array.isArray(entry) || entry.length !== 2) throw new TypeError("pool expects [key, item] pairs");
    const [key, item] = entry;
    checkKey(key);
    // Drop active keys even if they would be free by the time we reach them.
    // start checks again for a key started earlier in this batch.
    if (!running.has(key)) waiting.push([key, item]);
  }
  // Pop in submission order without shifting the rest of a large batch for every slot.
  return waiting.reverse();
}

async function* schedule(concurrency, source, worker, wake) {
  const indexed = Array.isArray(source);
  const queue = source instanceof Map ? source : null;
  const running = new Map(), completed = [];
  let index = 0, waiting, pending, resume;
  const settle = result => {
    completed.push(result);
    if (resume) { const resolve = resume; resume = undefined; resolve(); }
  };
  const start = (key, item) => {
    if (running.has(key)) return;
    const task = Promise.resolve().then(() => worker(item, key)).then(
      value => settle(indexed ? {index: key, value} : {key, item, value}),
      error => settle(indexed ? {index: key, error} : {key, item, error}),
    );
    running.set(key, {item, task});
  };
  // Never advance a Map iterator past the last pending entry: once done it would
  // no longer see items the consumer adds after a result or wake.
  const entries = queue?.entries();
  try {
    for (;;) {
      while (running.size < concurrency) {
        if (indexed) {
          if (index === source.length) break;
          start(index, source[index]);
          index++;
        } else if (queue) {
          if (!queue.size) break;
          const [key, item] = entries.next().value;
          checkKey(key);
          queue.delete(key);
          start(key, item);
        } else {
          if (!waiting?.length) {
            const items = new Map();
            for (const [key, {item}] of running) items.set(key, item);
            waiting = batch(await source(items, concurrency - running.size), running);
            if (!waiting.length) break;
          }
          const [key, item] = waiting.pop();
          start(key, item);
        }
      }
      if (!running.size) return;
      if (wake && !pending) {
        const received = wake(), woken = Promise.resolve(received);
        pending = {received};
        const ready = () => settle({woken});
        woken.then(ready, ready);
      }
      if (!completed.length) await new Promise(resolve => { resume = resolve; });
      const settled = completed.shift();
      if (settled.woken) {
        pending = undefined;
        yield {wake: await settled.woken};
      } else {
        // A key stays active until its result is yielded. Drop a duplicate even
        // if no slot freed up to inspect the queue while this key was active.
        queue?.delete(settled.key);
        running.delete(indexed ? settled.index : settled.key);
        yield settled;
      }
    }
  } finally {
    pending?.received?.release?.();
    if (running.size) {
      await Promise.allSettled(running.values().map(r => r.task));
      if (queue) for (const key of running.keys()) queue.delete(key);
    }
  }
}
