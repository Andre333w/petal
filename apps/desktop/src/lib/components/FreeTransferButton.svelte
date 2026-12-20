<!--
  Free file transfer switch of the sharer (feature 4b): the meeting window's
  top bar and the Petal View title bar. Neutral and icon-only while files still
  need approval; amber with a label while they move without asking, because
  that is the state the sharer must not miss. The state is always the native
  one passed in; a click only asks for the opposite.
-->
<script lang="ts">
  import { freeTransferLabel, freeTransferNextEnabled } from '#lib/fileTransfer.js';
  import type { FreeFileTransferSummary } from '#lib/ipc.js';

  interface Props {
    summary: FreeFileTransferSummary;
    onToggle?: (enabled: boolean) => void;
    disabled?: boolean;
    /** 'bar' = meeting top bar, 'title' = the 40px Petal View title bar. */
    size?: 'bar' | 'title';
    /** Keep only the icon (still amber) where the label has no room. */
    iconOnly?: boolean;
  }
  let { summary, onToggle, disabled = false, size = 'bar', iconOnly = false }: Props = $props();
  const on = $derived(summary.enabled > 0);
  const label = $derived(freeTransferLabel(summary));
</script>

<button
  type="button"
  class="free-transfer size-{size}"
  class:on
  class:icon-only={iconOnly || !on}
  data-free-transfer={on ? 'on' : 'off'}
  aria-pressed={on}
  aria-label={label}
  title={size === 'title' ? label : undefined}
  {disabled}
  onclick={(event) => {
    event.stopPropagation();
    onToggle?.(freeTransferNextEnabled(summary));
  }}
  onmousedown={(event) => event.stopPropagation()}
>
  <svg viewBox="0 0 24 24" aria-hidden="true" focusable="false">
    <path d="M7 20V5M3 9l4-4 4 4" />
    <path d="M17 4v15M13 15l4 4 4-4" />
  </svg>
  {#if on && !iconOnly}<span>Free files on</span>{/if}
</button>

<style>
  .free-transfer {
    position: relative;
    display: inline-flex;
    align-items: center;
    justify-content: center;
    gap: 5px;
    flex: 0 0 auto;
    padding: 0 9px;
    border: 0;
    border-radius: var(--radius-chip);
    background: transparent;
    color: var(--text-soft);
    font: 700 var(--text-micro) / 1 var(--font-ui);
    white-space: nowrap;
    cursor: pointer;
    transition:
      background-color var(--motion-fast) var(--ease-standard),
      color var(--motion-fast) var(--ease-standard);
  }

  .size-bar {
    height: var(--topbar-control-height, 24px);
  }

  .size-bar.icon-only {
    width: var(--topbar-control-height, 24px);
    padding: 0;
  }

  .size-title {
    height: 40px;
    border-radius: var(--radius-control);
    background: var(--fill-base);
  }

  .size-title.icon-only {
    width: 40px;
    padding: 0;
  }

  .free-transfer:hover:not(:disabled) {
    background: var(--fill-bright);
    color: var(--text-strong);
  }

  .free-transfer.on,
  .free-transfer.on:hover:not(:disabled) {
    background: var(--warning);
    color: var(--warning-bg);
  }

  .free-transfer:focus-visible {
    outline: 2px solid var(--id-blue);
    outline-offset: 2px;
  }

  .free-transfer:disabled {
    opacity: var(--disabled-opacity);
    cursor: default;
  }

  svg {
    width: 14px;
    height: 14px;
    fill: none;
    stroke: currentColor;
    stroke-width: 2.1;
    stroke-linecap: round;
    stroke-linejoin: round;
    pointer-events: none;
  }

  .size-title svg {
    width: 18px;
    height: 18px;
  }

  @media (prefers-reduced-motion: reduce) {
    .free-transfer {
      transition: none;
    }
  }
</style>
