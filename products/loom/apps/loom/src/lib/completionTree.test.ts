import { describe, expect, it } from 'vitest';
import { CompletionTree, TREE_KEYS } from './completionTree';
const edges = Array.from({ length: 8 }, (_, token_id) => ({ token_id, text: ` ${token_id}` }));
describe('eight-way token tree', () => {
  it('grows 8, 64 and 512 edges without blocking the first eight', () => {
    const tree = new CompletionTree('scope', 'Writing', '');
    expect(tree.nextMissing()).toEqual([]);
    tree.install([], edges);
    expect(tree.choices).toEqual(edges);
    let count = 8;
    while (tree.nextMissing()) {
      const path = tree.nextMissing()!;
      expect(path.length).toBeLessThan(3);
      expect(tree.install(path, edges)).toBe(true);
      count += 8;
    }
    expect(count).toBe(8 + 64 + 512);
    expect(tree.nodes.size).toBe(73);
  });
  it('prioritizes the chosen path and retains already prepared children', () => {
    const tree = new CompletionTree('scope', 'Writing', '');
    tree.install([], edges); tree.install([5], edges); tree.install([0], edges);
    expect(tree.follow('Writing 5', '')).toBe(true);
    expect(tree.choices).toEqual(edges);
    expect(tree.nextMissing()).toEqual([5, 0]);
    expect(tree.nodes.has('0')).toBe(false);
    expect(tree.install([0, 0], edges)).toBe(false);
  });
  it('follows ordinary typing across cached token boundaries and supports exact backtracking', () => {
    const tree = new CompletionTree('scope', 'Writing', '!');
    tree.install([], edges); tree.install([2], edges);
    expect(tree.follow('Writing 2 7', '!')).toBe(true);
    expect(tree.path).toEqual([2, 7]);
    expect(tree.follow('Writing 2', '!')).toBe(true);
    expect(tree.path).toEqual([2]);
    expect(tree.follow('Writing 2', 'different')).toBe(false);
    expect(tree.follow('unrelated text', '!')).toBe(false);
  });
  it('never replaces a published node or admits malformed edges', () => {
    const tree = new CompletionTree('scope', 'Writing', '');
    expect(tree.install([], edges)).toBe(true);
    expect(tree.install([], [...edges].reverse())).toBe(false);
    expect(tree.choices).toEqual(edges);
    expect(tree.install([0], [edges[0], edges[0]])).toBe(false);
    expect(tree.install([99], edges)).toBe(false);
    expect(TREE_KEYS).toEqual(['KeyE', 'KeyS', 'KeyD', 'KeyF', 'KeyI', 'KeyJ', 'KeyK', 'KeyL']);
  });
  it('bounds retained ancestry and resets long paths before native limits', () => {
    const tree = new CompletionTree('scope', 'Writing', '');
    for (let depth = 0; depth < 48; depth++) {
      tree.install(tree.path, edges);
      expect(tree.follow(tree.prefix + edges[0].text, '')).toBe(true);
      expect(tree.nodes.size).toBeLessThanOrEqual(48);
    }
    expect(tree.follow(tree.prefix + edges[0].text, '')).toBe(false);
  });
});

it('keeps exact selected ancestry when different token splits spell identical text', () => {
  const tree = new CompletionTree('scope', '', '');
  const a = { token_id: 1, text: 'a' }, ab = { token_id: 2, text: 'ab' };
  const b = { token_id: 3, text: 'b' }, c = { token_id: 4, text: 'c' };
  tree.install([], [a, ab]); tree.install([1], [b]); tree.install([1, 3], [c]);
  expect(tree.choose(a)).toBe(true);
  expect(tree.choose(b)).toBe(true);
  expect(tree.prefix).toBe('ab'); expect(tree.path).toEqual([1, 3]);
  expect(tree.choose(c)).toBe(true);
  expect(tree.follow('ab', '')).toBe(true);
  expect(tree.path).toEqual([1, 3]);
  expect(tree.follow('a', '')).toBe(true);
  expect(tree.follow('ab', '')).toBe(true);
  expect(tree.path).toEqual([1, 3]);
});
