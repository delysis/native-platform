<script lang="ts">
  import TokenTreePad from './TokenTreePad.svelte';
  import { CompletionTree } from './completionTree';
  import type { TokenTreeEdge } from './ipc';
  const edges = Array.from({ length: 8 }, (_, token_id) => ({ token_id, text: ` ${token_id}` }));
  let tree = new CompletionTree('fixture', 'Writing', '');
  tree.install([], edges);
  tree.install([0], edges);
  tree.install([0, 4], edges);
  let value = 'Writing';
  let writing: HTMLTextAreaElement;
  let disabled = false;
  export function block() { disabled = true; }
  function accept(edge: TokenTreeEdge, key: string) {
    if (key !== tree.nodeKey || document.activeElement !== writing || writing.value !== tree.prefix) return;
    writing.setRangeText(edge.text, writing.selectionStart, writing.selectionEnd, 'end');
    value = writing.value;
    tree.follow(value, ''); tree = tree;
  }
</script>
<section class="editor-stage" style="position:relative;height:400px;width:650px">
  <textarea aria-label="Writing" bind:this={writing} bind:value></textarea>
  <TokenTreePad choices={tree.choices} nodeKey={tree.nodeKey} blocked={disabled} onAccept={accept} />
</section>
