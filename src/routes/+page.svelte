<script lang="ts">
  import { onMount, tick } from 'svelte';
  import { open } from '@tauri-apps/plugin-dialog';
  import { revealItemInDir } from '@tauri-apps/plugin-opener';
  import { getCurrentWindow } from '@tauri-apps/api/window';
  import {
    ArchiveFileIcon,
    Button,
    Dropdown,
    ModalDialog,
    Notification,
    ProgressBar,
    TitleBar,
    TrashIcon,
    getSystem7WindowStyle
  } from '@lkmc/system7-ui';

  import type { QualityTier, ShrinkJob, SystemColors } from '#lib/types.ts';
  import { TauriService } from '#lib/tauri.ts';
  import { WindowManager } from '#lib/windowManager.ts';
  import { notifications } from '#lib/util/notifications.ts';
  import { formatBytes, formatSaving } from '#lib/util/format.ts';
  import { SHORTCUTS } from '#lib/shortcuts.ts';

  const QUALITY_OPTIONS: { value: QualityTier; label: string }[] = [
    { value: 'veryhigh', label: 'Very High' },
    { value: 'high', label: 'High' },
    { value: 'medium', label: 'Medium' },
    { value: 'low', label: 'Low' },
    { value: 'verylow', label: 'Very Low' },
    { value: 'terrible', label: 'Terrible' },
    { value: 'atrocious', label: 'Atrocious' }
  ];
  const QUALITY_STORAGE_KEY = 'shrinkpub.quality';

  const appWindow = getCurrentWindow();
  const windowManager = new WindowManager();

  let jobs = $state<ShrinkJob[]>([]);
  let defaultQuality = $state<QualityTier>('medium');
  let settingsOpen = $state(false);
  let windowFocused = $state(true);
  let isWindowShaded = $state(false);
  let isDropActive = $state(false);
  let systemColors = $state<SystemColors | null>(null);

  const windowStyle = $derived(systemColors ? getSystem7WindowStyle(systemColors) : '');
  const totalSaved = $derived(
    jobs
      .filter((job) => job.status === 'done' && job.outcome)
      .reduce((sum, job) => sum + Math.max(0, job.outcome!.input_bytes - job.outcome!.output_bytes), 0)
  );
  const doneCount = $derived(jobs.filter((job) => job.status === 'done').length);

  onMount(() => {
    loadPersistedQuality();
    void loadSystemColors();

    const unlistenFocus = appWindow.onFocusChanged(({ payload }) => {
      windowFocused = payload;
    });

    const unlistenProgress = TauriService.listenShrinkProgress((progress) => {
      const job = jobs.find((candidate) => candidate.id === progress.job_id);
      if (job && job.status === 'working') {
        job.progress = progress;
      }
    });

    const unlistenDrop = appWindow.onDragDropEvent((event) => {
      if (event.payload.type === 'enter' || event.payload.type === 'over') {
        isDropActive = true;
      } else if (event.payload.type === 'leave') {
        isDropActive = false;
      } else if (event.payload.type === 'drop') {
        isDropActive = false;
        void addPaths(event.payload.paths);
      }
    });

    window.addEventListener('keydown', handleKeydown);

    return () => {
      window.removeEventListener('keydown', handleKeydown);
      unlistenFocus.then((fn) => fn());
      unlistenProgress.then((fn) => fn());
      unlistenDrop.then((fn) => fn());
    };
  });

  function loadPersistedQuality() {
    try {
      const stored = localStorage.getItem(QUALITY_STORAGE_KEY);
      if (stored && QUALITY_OPTIONS.some((option) => option.value === stored)) {
        defaultQuality = stored as QualityTier;
      }
    } catch {
      // localStorage unavailable: keep the default.
    }
  }

  function persistDefaultQuality(value: string) {
    try {
      localStorage.setItem(QUALITY_STORAGE_KEY, value);
    } catch {
      // Not fatal — the choice just won't survive a restart.
    }
  }

  async function loadSystemColors() {
    try {
      systemColors = await TauriService.getSystemColors();
    } catch {
      systemColors = null;
    }
  }

  async function chooseFiles() {
    const selected = await open({
      multiple: true,
      filters: [{ name: 'EPUB', extensions: ['epub'] }]
    });
    if (!selected) return;
    await addPaths(Array.isArray(selected) ? selected : [selected]);
  }

  function isTypingTarget(target: EventTarget | null): boolean {
    if (!(target instanceof HTMLElement)) return false;
    if (target.isContentEditable) return true;
    return target.closest('input, textarea, select, [contenteditable=""], [contenteditable="true"]') !== null;
  }

  function handleKeydown(event: KeyboardEvent) {
    if (event.defaultPrevented || event.isComposing) return;
    const mod = event.metaKey || event.ctrlKey;
    if (mod && !event.altKey && !event.shiftKey) {
      if (event.key.toLowerCase() === 'o' || event.code === 'KeyO') {
        event.preventDefault();
        void chooseFiles();
        return;
      }
      if (event.key === ',' || event.code === 'Comma') {
        event.preventDefault();
        settingsOpen = true;
        return;
      }
    }
    if ((event.key === 'Delete' || event.key === 'Backspace') && !mod && !event.altKey) {
      if (isTypingTarget(event.target)) return;
      const target = event.target instanceof HTMLElement ? event.target : null;
      const row = target?.closest<HTMLElement>('[data-job-id]');
      if (!row?.dataset.jobId) return;
      event.preventDefault();
      void removeJob(row.dataset.jobId);
    }
  }

  function handleContentDoubleClick(event: MouseEvent) {
    if (event.defaultPrevented) return;
    const target = event.target instanceof HTMLElement ? event.target : null;
    if (target?.closest('button, select, input, textarea, a, li, [role="dialog"]')) return;
    void chooseFiles();
  }

  async function addPaths(paths: string[]) {
    if (paths.length === 0) return;

    let infos;
    try {
      infos = await TauriService.inspectPaths(paths);
    } catch (error) {
      notifications.add(error instanceof Error ? error.message : String(error), 'error');
      return;
    }

    for (const info of infos) {
      // Skip files that are already in the list and not finished.
      const active = jobs.some(
        (job) => job.path === info.path && job.status === 'working'
      );
      if (active) continue;

      const job: ShrinkJob = {
        id: crypto.randomUUID(),
        path: info.path,
        name: info.name,
        sizeBytes: info.size_bytes,
        quality: defaultQuality,
        shrinkable: !info.is_dir && info.is_epub,
        status: 'working',
        progress: null,
        outcome: null,
        error: null
      };

      if (info.is_dir) {
        job.status = 'error';
        job.error = 'Folders are not supported — drop .epub files.';
      } else if (!info.is_epub) {
        job.status = 'error';
        job.error = "I'm no EPUB yet!";
      }

      jobs.push(job);
      if (job.status === 'working') {
        void runJob(job.id);
      }
    }
  }

  async function runJob(jobId: string) {
    const job = jobs.find((candidate) => candidate.id === jobId);
    if (!job) return;
    try {
      const outcome = await TauriService.shrinkEpubFile(job.id, job.path, job.quality);
      job.outcome = outcome;
      job.status = 'done';
    } catch (error) {
      job.error = error instanceof Error ? error.message : String(error);
      job.status = 'error';
      notifications.add(`${job.name}: ${job.error}`, 'error');
    } finally {
      job.progress = null;
    }
  }

  /** A finished row's quality was changed: shrink that book again at the new
   *  tier. The previous output stays on disk (nothing is ever deleted); the
   *  row shows the newest result. */
  function reshrink(job: ShrinkJob) {
    if (!job.shrinkable || job.status === 'working') return;
    job.status = 'working';
    job.outcome = null;
    job.error = null;
    job.progress = null;
    void runJob(job.id);
  }

  async function removeJob(jobId: string) {
    const index = jobs.findIndex((job) => job.id === jobId);
    if (index < 0) return;
    jobs = jobs.filter((job) => job.id !== jobId);
    await tick();
    const next = jobs[Math.min(index, jobs.length - 1)];
    if (next) {
      document.querySelector<HTMLElement>(`[data-job-id="${CSS.escape(next.id)}"]`)?.focus();
    } else {
      document.querySelector<HTMLElement>('.empty-state button')?.focus();
    }
  }

  function clearFinished() {
    jobs = jobs.filter((job) => job.status === 'working');
  }

  async function revealOutput(job: ShrinkJob) {
    if (!job.outcome) return;
    try {
      await revealItemInDir(job.outcome.output_path);
    } catch (error) {
      notifications.add(error instanceof Error ? error.message : String(error), 'error');
    }
  }

  function jobDetail(job: ShrinkJob): string {
    if (job.status === 'done' && job.outcome) {
      const saving = formatSaving(job.outcome.input_bytes, job.outcome.output_bytes);
      const sizes = `${formatBytes(job.outcome.input_bytes)} → ${formatBytes(job.outcome.output_bytes)}`;
      const images = `${job.outcome.images_recompressed} images recompressed`;
      return saving ? `${sizes} · saved ${saving} · ${images}` : `${sizes} · nothing saved · ${images}`;
    }
    if (job.status === 'error' && job.error) {
      return job.error;
    }
    return formatBytes(job.sizeBytes);
  }

  function handleWindowClose() {
    void windowManager.close();
  }

  async function handleWindowShade() {
    isWindowShaded = await windowManager.toggleShade();
  }

  function handleWindowDrag() {
    void windowManager.startDragging();
  }

</script>

<div
  class="window-frame s7-root"
  class:window-unfocused={!windowFocused}
  class:drop-active={isDropActive}
  style={windowStyle}
>
  <TitleBar
    title="ShrinkPub"
    focused={windowFocused}
    closable
    shadeable
    draggable
    onclose={handleWindowClose}
    onshade={handleWindowShade}
    ondragstart={handleWindowDrag}
  />

  {#if !isWindowShaded}
    <main class="content" ondblclick={handleContentDoubleClick}>
      {#if jobs.length === 0}
        <div class="empty-state">
          <div class="arrow" aria-hidden="true">⇩</div>
          <p class="headline">Bring out your EPUBs!</p>
          <p class="subline">Drop .epub files anywhere in this window, or</p>
          <Button onclick={chooseFiles} title={`Choose EPUB files (${SHORTCUTS.open})`}>Choose Files…</Button>
        </div>
      {:else}
        <ul class="file-list">
          {#each jobs as job (job.id)}
            <!-- A focusable row so Delete/Backspace can remove the focused book. -->
            <!-- svelte-ignore a11y_no_noninteractive_tabindex -->
            <li class="file-row" class:failed={job.status === 'error'} data-job-id={job.id} tabindex="0">
              <span class="file-icon"><ArchiveFileIcon size={28} alt="" /></span>
              <span class="texts">
                <span class="file-name" title={job.path}>{job.name}</span>
                {#if job.status === 'working'}
                  <span class="working">
                    <ProgressBar
                      value={job.progress ? job.progress.index + 1 : 0}
                      max={job.progress ? job.progress.total : 1}
                      height={10}
                      indeterminate={!job.progress}
                      ariaLabel={`Shrinking ${job.name}`}
                    />
                    <span class="meta">{job.progress ? job.progress.entry_name : 'Starting…'}</span>
                  </span>
                {:else}
                  <span class="meta" class:error-text={job.status === 'error'}>{jobDetail(job)}</span>
                {/if}
              </span>
              <span class="row-actions">
                {#if job.shrinkable}
                  <span class="row-quality">
                    <Dropdown
                      options={QUALITY_OPTIONS}
                      bind:value={job.quality}
                      disabled={job.status === 'working'}
                      title="Quality for this book — changing it shrinks it again"
                      onchange={() => reshrink(job)}
                    />
                  </span>
                {/if}
                {#if job.status === 'done'}
                  <Button onclick={() => revealOutput(job)}>Show</Button>
                {/if}
                <Button variant="icon" onclick={() => void removeJob(job.id)} title={`Remove from list (${SHORTCUTS.remove})`}>
                  <TrashIcon size={16} alt="Remove" />
                </Button>
              </span>
            </li>
          {/each}
        </ul>
        <div class="list-actions">
          <Button onclick={chooseFiles} title={`Add EPUB files (${SHORTCUTS.open})`}>Add Files…</Button>
          <Button onclick={clearFinished} disabled={jobs.every((job) => job.status === 'working')}>
            Clear Finished
          </Button>
        </div>
      {/if}
    </main>

    <footer class="settings-bar">
      <Button onclick={() => (settingsOpen = true)} title={`Settings (${SHORTCUTS.settings})`}>Settings…</Button>
      {#if doneCount > 0 && totalSaved > 0}
        <span class="summary">Saved {formatBytes(totalSaved)} across {doneCount} {doneCount === 1 ? 'book' : 'books'}</span>
      {/if}
    </footer>
  {/if}

  {#if settingsOpen}
    <ModalDialog width="380px" onclose={() => (settingsOpen = false)}>
      <div class="settings-panel">
        <h2 class="settings-title">Settings</h2>
        <div class="s7-form-group">
          <label for="default-quality">Default quality</label>
          <Dropdown
            id="default-quality"
            options={QUALITY_OPTIONS}
            bind:value={defaultQuality}
            onchange={persistDefaultQuality}
          />
        </div>
        <p class="settings-hint">
          Newly added books start shrinking at this quality. Every book also has its own
          selector in the list — changing it shrinks that book again at the new quality.
        </p>
        <div class="s7-actions">
          <Button variant="primary" onclick={() => (settingsOpen = false)}>Done</Button>
        </div>
      </div>
    </ModalDialog>
  {/if}

  <Notification notifications={$notifications} ondismiss={(id) => notifications.remove(id)} />
</div>

<style>
  .window-frame {
    display: flex;
    flex-direction: column;
    height: 100vh;
    overflow: hidden;
    background: var(--system7-color-paper, #fff);
  }

  .drop-active .content {
    outline: 3px dashed var(--system7-color-ink, #000);
    outline-offset: -8px;
    background: var(--system7-color-highlight, #dcdcdc);
  }

  .content {
    flex: 1;
    overflow-y: auto;
    display: flex;
    flex-direction: column;
  }

  .empty-state {
    flex: 1;
    display: flex;
    flex-direction: column;
    align-items: center;
    justify-content: center;
    gap: 8px;
    text-align: center;
    padding: 24px;
  }

  .empty-state .arrow {
    font-size: 64px;
    line-height: 1;
  }

  .empty-state .headline {
    margin: 0;
    font-weight: bold;
  }

  .empty-state .subline {
    margin: 0 0 8px;
    font-size: 18px;
    opacity: 0.75;
  }

  .file-list {
    list-style: none;
    margin: 0;
    padding: 0;
  }

  .file-row {
    display: flex;
    align-items: center;
    gap: 10px;
    padding: 8px 12px;
    border-bottom: 1px solid color-mix(in srgb, var(--system7-color-ink, #000) 15%, transparent);
  }

  .file-row:focus {
    outline: 2px dotted var(--system7-color-ink, #000);
    outline-offset: -3px;
  }

  .file-icon {
    flex: none;
    line-height: 0;
  }

  .texts {
    flex: 1;
    min-width: 0;
    display: flex;
    flex-direction: column;
    gap: 2px;
  }

  .file-name {
    font-weight: bold;
    white-space: nowrap;
    overflow: hidden;
    text-overflow: ellipsis;
  }

  .working {
    display: flex;
    flex-direction: column;
    gap: 2px;
  }

  .meta {
    font-size: 18px;
    opacity: 0.75;
    white-space: nowrap;
    overflow: hidden;
    text-overflow: ellipsis;
  }

  .meta.error-text {
    color: var(--system7-color-error, #b00020);
    opacity: 1;
  }

  .row-actions {
    flex: none;
    display: flex;
    align-items: center;
    gap: 6px;
  }

  .list-actions {
    display: flex;
    gap: 10px;
    padding: 10px 12px;
  }

  .settings-bar {
    flex: none;
    display: flex;
    align-items: center;
    gap: 10px;
    padding: 8px 12px;
    border-top: 2px solid var(--system7-color-ink, #000);
    background: var(--system7-color-paper, #fff);
  }

  /* The library dropdown's 180px min-width is too wide for a list row. */
  .row-quality :global(.sys7-dropdown) {
    min-width: 120px;
  }

  .settings-title {
    margin: 0 0 12px;
  }

  .settings-hint {
    margin: 12px 0 0;
    font-size: 18px;
    opacity: 0.75;
  }

  .settings-panel :global(.s7-actions) {
    margin-top: 16px;
  }

  .summary {
    margin-left: auto;
    font-size: 18px;
    opacity: 0.75;
    white-space: nowrap;
    overflow: hidden;
    text-overflow: ellipsis;
  }
</style>
