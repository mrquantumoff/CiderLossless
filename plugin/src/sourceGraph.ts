// Cider 4.1 hides the per-track source nodes of its Web Audio graph, and splices stages such as
// Sing (vocal removal) and tempo alignment in directly behind them. A lossless deck only goes
// through those stages if it is wired exactly like the source it stands in for, so this watches
// the graph being wired and lets a deck mirror a source's connections as they change.

const nativeConnect = AudioNode.prototype.connect as (this: AudioNode, ...args: any[]) => any;
const nativeDisconnect = AudioNode.prototype.disconnect as (this: AudioNode, ...args: any[]) => void;

interface TrackedSource {
  outputs: Set<AudioNode>;
  followers: Set<AudioNode>;
}

const sourceByElement = new WeakMap<HTMLMediaElement, MediaElementAudioSourceNode>();
const tracked = new WeakMap<AudioNode, TrackedSource>();
let installed = false;

function track(source: MediaElementAudioSourceNode): TrackedSource {
  let entry = tracked.get(source);
  if (!entry) {
    entry = { outputs: new Set(), followers: new Set() };
    tracked.set(source, entry);
    sourceByElement.set(source.mediaElement, source);
  }
  return entry;
}

function quietly(fn: () => void): void {
  try {
    fn();
  } catch {
    // The edge is already gone, or the graph was torn down.
  }
}

/** Starts watching. Connections made before this are unknown until Cider next changes them. */
export function watchSourceGraph(): void {
  if (installed) return;
  installed = true;

  AudioNode.prototype.connect = function (this: AudioNode, ...args: any[]) {
    const result = nativeConnect.apply(this, args);
    if (this instanceof MediaElementAudioSourceNode && args[0] instanceof AudioNode) {
      const { outputs, followers } = track(this);
      outputs.add(args[0]);
      for (const f of followers) quietly(() => nativeConnect.call(f, args[0]));
    }
    return result;
  } as typeof AudioNode.prototype.connect;

  AudioNode.prototype.disconnect = function (this: AudioNode, ...args: any[]) {
    nativeDisconnect.apply(this, args);
    if (!(this instanceof MediaElementAudioSourceNode)) return;
    const { outputs, followers } = track(this);
    const gone = args[0] instanceof AudioNode ? [args[0]] : [...outputs];
    for (const node of gone) {
      if (!outputs.delete(node)) continue;
      for (const f of followers) quietly(() => nativeDisconnect.call(f, node));
    }
  } as typeof AudioNode.prototype.disconnect;
}

/** The source node playing `el`, if where its audio goes is known. */
export function knownSource(el: HTMLMediaElement | null): AudioNode | null {
  const source = el && sourceByElement.get(el);
  const outputs = source && tracked.get(source)?.outputs;
  // An analyser is only a side tap (the visualizer).
  return source && outputs && [...outputs].some((n) => !(n instanceof AnalyserNode)) ? source : null;
}

/** Wires `node` like `source`, now and whenever Cider rewires it. */
export function followSource(source: AudioNode, node: AudioNode): void {
  const entry = tracked.get(source);
  if (!entry || entry.followers.has(node)) return;
  entry.followers.add(node);
  for (const out of entry.outputs) quietly(() => nativeConnect.call(node, out));
}

export function unfollowSource(source: AudioNode, node: AudioNode): void {
  const entry = tracked.get(source);
  if (!entry?.followers.delete(node)) return;
  for (const out of entry.outputs) quietly(() => nativeDisconnect.call(node, out));
}
