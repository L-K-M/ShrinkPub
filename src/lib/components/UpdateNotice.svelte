<script lang="ts">
  import { onMount } from 'svelte';
  import { Button } from '@lkmc/system7-ui';
  import { checkForUpdate, skipVersion, openReleasePage, type UpdateInfo } from '#lib/updateChecker.ts';

  // The update to surface, or null when up to date / skipped.
  let update = $state<UpdateInfo | null>(null);

  onMount(async () => {
    update = await checkForUpdate();
  });

  function view() {
    if (update) openReleasePage(update.url);
  }

  function skip() {
    if (update) skipVersion(update.version);
    update = null;
  }
</script>

{#if update}
  <div class="update-notice" role="status" aria-live="polite">
    <p class="message">ShrinkPub <strong>{update.version}</strong> is available.</p>
    <div class="actions">
      <Button onclick={skip}>Skip Version</Button>
      <Button variant="primary" onclick={view}>View on GitHub</Button>
    </div>
  </div>
{/if}

<style>
  /* One line of its own in the footer: it takes the whole first row, so the
     controls after it move below it and nothing is covered. With a version
     number of the usual length the line fits into the smallest window (540 px);
     with a longer one the buttons drop to a second row instead of shrinking. */
  .update-notice {
    flex: 0 0 100%;
    display: flex;
    flex-wrap: wrap;
    align-items: center;
    gap: 10px;
    font-family: 'Geneva', 'Verdana', 'Helvetica', sans-serif;
    color: var(--system7-color-ink, #000);
  }

  /* Sized here and not on the line: the library's font rule sets every element
     inside the themed root to 24 px. */
  .message {
    flex: 0 0 auto;
    margin: 0;
    font-size: 18px;
    white-space: nowrap;
  }

  .actions {
    flex: none;
    display: flex;
    align-items: center;
    gap: 10px;
    margin-left: auto;
  }

  .actions :global(.sys7-btn) {
    white-space: nowrap;
  }
</style>
