<script lang="ts">
  import { onMount, tick } from 'svelte';
  import { compositionOwnsKey } from './textEditingInteractions';
  import { TREE_KEYS } from './completionTree';
  import { listenForTokenChoice, type TokenTreeEdge } from './ipc';
  export let choices: readonly TokenTreeEdge[] = [];
  export let nodeKey = '';
  export let focused = true;
  export let blocked = false;
  export let onAccept: (edge: TokenTreeEdge, nodeKey: string) => void = () => {};
  export let onReverse: () => boolean = () => false;
  export let onExit: () => void = () => {};
  let held = false;
  let frameAt = Date.now();
  $: { nodeKey; frameAt = Date.now(); }
  const pressed = new Set<string>();
  let element: HTMLDivElement | undefined;
  const label = (text: string): string => text.replace(/\n/gu, '↵').replace(/\t/gu, '⇥').replace(/^ +$/u, '␠');
  function reset(): void { held = false; pressed.clear(); }
  $: if (!focused || blocked) reset();
  function accept(index: number): void {
    const edge = choices[index];
    const button = element?.querySelector<HTMLButtonElement>(`[data-slot="${index}"]`);
    if (!edge || !button || button.disabled || button.dataset.node !== nodeKey ||
      button.querySelector('[data-edge]')?.textContent !== label(edge.text)) return;
    onAccept(edge, nodeKey);
  }
  function down(event: KeyboardEvent): void {
    if (!focused || blocked || event.defaultPrevented || compositionOwnsKey(event) || event.metaKey || event.ctrlKey ||
      !(event.target instanceof Element) || !event.target.closest('.editor-stage') ||
      event.target.closest('input,button,select')) return;
    if (event.key === 'Alt') { held = true; return; }
    if (!event.altKey) return;
    held = true;
    if (event.key === 'Escape') { event.preventDefault(); event.stopPropagation(); reset(); onExit(); return; }
    if (event.key === 'ArrowLeft' && onReverse()) { event.preventDefault(); event.stopPropagation(); return; }
    const index = TREE_KEYS.indexOf(event.code as typeof TREE_KEYS[number]);
    if (index < 0) return;
    event.preventDefault(); event.stopPropagation();
    if (event.repeat || pressed.has(event.code)) return;
    pressed.add(event.code); accept(index);
  }
  function up(event: KeyboardEvent): void {
    pressed.delete(event.code);
    if (event.key === 'Alt' || !event.altKey) reset();
  }
  onMount(() => {
    let disposed = false;
    let unlisten: (() => void) | undefined;
    void listenForTokenChoice(async (slot, timestamp) => {
      if (disposed || !focused || blocked || timestamp < frameAt || !Number.isInteger(slot) || slot < 0 || slot >= 8) return;
      const key = nodeKey, wasHeld = held;
      held = true;
      await tick();
      if (!disposed && focused && !blocked && key === nodeKey) accept(slot);
      if (!wasHeld) held = false;
    }).then(stop => { if (disposed) stop(); else unlisten = stop; });
    window.addEventListener('keydown', down, true);
    window.addEventListener('keyup', up, true);
    window.addEventListener('blur', reset);
    return () => {
      disposed = true; unlisten?.();
      window.removeEventListener('keydown', down, true);
      window.removeEventListener('keyup', up, true);
      window.removeEventListener('blur', reset);
    };
  });
</script>
{#if held && focused && !blocked}
  <div class="token-tree-pad" role="group" aria-label="Token choices" bind:this={element}>
    {#each TREE_KEYS as code, index}
      {@const edge = choices[index]}
      <button type="button" data-slot={index} data-node={nodeKey}
        disabled={!edge} aria-label={`${code.slice(3)}: ${edge ? label(edge.text) : 'Pending'}`}
        title={`Option+${code.slice(3)}`} on:mousedown|preventDefault on:click={() => accept(index)}>
        <kbd>{code.slice(3)}</kbd><span data-edge>{edge ? label(edge.text) : '·'}</span>
      </button>
    {/each}
  </div>
{/if}
<style>
  .token-tree-pad { position: absolute; bottom: 1rem; left: 50%; transform: translateX(-50%); z-index: 20;
    display: grid; grid-template-columns: repeat(4, minmax(4.5rem, 1fr)); gap: .3rem;
    max-width: calc(100% - 2rem); padding: .45rem; border: 1px solid color-mix(in srgb, currentColor 15%, transparent);
    border-radius: .6rem; background: var(--paper, #f8f8f8); color: var(--ink, #242424); }
  button { display: flex; align-items: baseline; gap: .55rem; min-height: 2.4rem; padding: .35rem .6rem;
    border: 0; border-radius: .3rem; color: inherit; background: transparent; text-align: left; }
  button:hover { background: color-mix(in srgb, currentColor 8%, transparent); }
  button:disabled { opacity: .35; }
  kbd { opacity: .5; font: inherit; font-size: .7rem; }
  [data-edge] { white-space: pre; overflow: hidden; text-overflow: ellipsis; }
</style>
