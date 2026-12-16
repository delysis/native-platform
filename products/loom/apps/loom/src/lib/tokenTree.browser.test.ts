import { mount, tick, unmount } from 'svelte';
import { afterEach, expect, it } from 'vitest';
import { page, userEvent } from 'vitest/browser';
import Harness from './TokenTreeBrowserHarness.svelte';
let harness: ReturnType<typeof Harness> | undefined;
afterEach(async () => { if (harness) await unmount(harness); document.body.replaceChildren(); });
async function open() {
  const target = document.createElement('div'); document.body.append(target);
  harness = mount(Harness, { target });
  const field = page.getByRole('textbox', { name: 'Writing' });
  await field.click(); await userEvent.keyboard('{End}');
  return field.element() as HTMLTextAreaElement;
}
it('shows eight short choices and advances three cached levels with physical ESDF/IJKL keys', async () => {
  const field = await open();
  const rect = field.getBoundingClientRect().toJSON();
  await userEvent.keyboard('{Alt>}');
  await expect.element(page.getByRole('group', { name: 'Token choices' })).toBeVisible();
  expect(document.querySelectorAll('.token-tree-pad button')).toHaveLength(8);
  expect([...document.querySelectorAll('[data-edge]')].map(node => node.textContent)).toEqual(
    [' 0', ' 1', ' 2', ' 3', ' 4', ' 5', ' 6', ' 7']);
  await userEvent.keyboard('[KeyE][KeyI][KeyL]{/Alt}');
  expect(field.value).toBe('Writing 0 4 7');
  expect(field.getBoundingClientRect().toJSON()).toEqual(rect);
  expect(document.querySelector('.token-tree-pad')).toBeNull();
});
it('leaves ordinary letters as writing and rejects repeated held keys', async () => {
  const field = await open();
  await userEvent.keyboard('{Alt>}[KeyE>3][/KeyE]{/Alt}');
  expect(field.value).toBe('Writing 0');
  await userEvent.keyboard('esdfijkl');
  expect(field.value).toBe('Writing 0esdfijkl');
});
it('rejects altered DOM choice text and revoked interaction', async () => {
  const field = await open();
  await userEvent.keyboard('{Alt>}');
  document.querySelector('[data-slot="0"] [data-edge]')!.textContent = 'wrong';
  await userEvent.keyboard('[KeyE]');
  expect(field.value).toBe('Writing');
  harness!.block(); await tick();
  expect(document.querySelector('.token-tree-pad')).toBeNull();
  await userEvent.keyboard('[KeyI]{/Alt}');
  expect(field.value).not.toContain(' 4');
});
