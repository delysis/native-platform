import type { TokenTreeEdge } from './ipc';

export const TREE_KEYS = ['KeyE', 'KeyS', 'KeyD', 'KeyF', 'KeyI', 'KeyJ', 'KeyK', 'KeyL'] as const;
export const TREE_DEPTH = 3;
const key = (path: readonly number[]): string => path.join(',');
const begins = (path: readonly number[], prefix: readonly number[]): boolean =>
  prefix.every((token, index) => path[index] === token);

/** Transient token edges. No speculative node is a manuscript edit. */
export class CompletionTree {
  readonly nodes = new Map<string, { path: number[]; text: string; edges: readonly TokenTreeEdge[] }>();
  path: number[] = [];
  prefix: string;
  constructor(readonly scope: string, readonly rootPrefix: string, readonly suffix: string) {
    this.prefix = rootPrefix;
  }
  get nodeKey(): string { return key(this.path); }
  get choices(): readonly TokenTreeEdge[] { return this.nodes.get(this.nodeKey)?.edges ?? []; }
  get prompt(): string {
    // Bound resident prose, keeping a UTF-16 surrogate pair intact at the cut.
    let start = Math.max(0, Math.floor(this.rootPrefix.length / 2048) * 2048 - 8192);
    if (start && /[\uDC00-\uDFFF]/u.test(this.rootPrefix[start])) start++;
    return this.rootPrefix.slice(start);
  }
  install(path: readonly number[], edges: readonly TokenTreeEdge[]): boolean {
    if (path.length > 63 || edges.length > 8 || new Set(edges.map(edge => edge.token_id)).size !== edges.length ||
      edges.some(edge => !Number.isInteger(edge.token_id) || edge.token_id < 0 || !edge.text)) return false;
    let text = this.rootPrefix;
    for (let i = 0; i < path.length; i++) {
      const edge = this.nodes.get(key(path.slice(0, i)))?.edges.find(edge => edge.token_id === path[i]);
      if (!edge) return false;
      text += edge.text;
    }
    if (!begins(path, this.path) && !begins(this.path, path)) return false;
    // A published key never changes its token while more lookahead arrives.
    if (this.nodes.has(key(path))) return false;
    this.nodes.set(key(path), { path: [...path], text, edges: edges.map(edge => ({ ...edge })) });
    this.prune();
    return true;
  }
  /** Reuse exact cached ancestry after either a key choice or ordinary typing. */
  follow(prefix: string, suffix: string): boolean {
    if (suffix !== this.suffix || this.path.length >= 48) return false;
    if (prefix === this.prefix) return true;
    let found: number[] | null = prefix === this.rootPrefix ? [] : null;
    for (const node of this.nodes.values()) {
      if (node.text === prefix) { found = node.path; break; }
      const edge = node.edges.find(edge => node.text + edge.text === prefix);
      if (edge) { found = [...node.path, edge.token_id]; break; }
    }
    if (!found) return false;
    this.path = [...found]; this.prefix = prefix; this.prune();
    return true;
  }
  nextMissing(): number[] | null {
    const queue: number[][] = [[...this.path]];
    for (let index = 0; index < queue.length; index++) {
      const path = queue[index];
      const node = this.nodes.get(key(path));
      if (!node) return path;
      if (path.length - this.path.length + 1 < TREE_DEPTH) {
        for (const edge of node.edges) queue.push([...path, edge.token_id]);
      }
    }
    return null;
  }
  private prune(): void {
    for (const [id, node] of this.nodes) {
      const ancestor = begins(this.path, node.path);
      const descendant = begins(node.path, this.path) && node.path.length < this.path.length + TREE_DEPTH;
      if (!ancestor && !descendant) this.nodes.delete(id);
    }
  }
}
