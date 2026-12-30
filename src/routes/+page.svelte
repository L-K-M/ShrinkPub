<script lang="ts">
  import { onMount } from 'svelte';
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
  // Large drops wait in a short queue instead of starting one blocking job per
  // book at once. This is the single place to change how many books shrink at
  // a time (the engine may also use several cores inside one book).
  const MAX_CONCURRENT_BOOKS = 2;
  // Run ids that still occupy a worker slot, including a run whose row was
  // removed or is stopping while the engine finishes its current picture.
  const activeRuns = new Set<string>();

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
  const hasActiveJobs = $derived(
    jobs.some((job) => job.status === 'working' || job.status === 'queued')
  );
  const hasFinishedJobs = $derived(
    jobs.some(
      (job) =>
        job.status !== 'working' && job.status !== 'stopping' && job.status !== 'queued'
    )
  );
  // A quiet live region for screen readers: status changes update this text
  // (waiting -> shrinking -> done), while per-entry progress does not.
  const statusSummary = $derived.by(() => {
    const counts = new Map<string, number>();
    for (const job of jobs) {
      const status = String(job.status);
      counts.set(status, (counts.get(status) ?? 0) + 1);
    }
    const order = ['queued', 'working', 'stopping', 'stopped', 'error', 'done'];
    const words: Record<string, string> = {
      queued: 'waiting',
      working: 'shrinking',
      stopping: 'stopping',
      stopped: 'stopped',
      error: 'failed',
      done: 'done'
    };
    return order
      .filter((status) => counts.has(status))
      .map((status) => `${counts.get(status)} ${words[status] ?? status}`)
      .join(', ');
  });

  onMount(() => {
    loadPersistedQuality();
    void loadSystemColors();

    const unlistenFocus = appWindow.onFocusChanged(({ payload }) => {
      windowFocused = payload;
    });

    const unlistenProgress = TauriService.listenShrinkProgress((progress) => {
      const job = jobs.find(
        (candidate) => candidate.runId === progress.job_id && candidate.status === 'working'
      );
      if (job) {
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

    return () => {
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

  async function addPaths(paths: string[]) {
    if (paths.length === 0) return;

    let infos;
    try {
      infos = await TauriService.inspectPaths(paths);
    } catch (error) {
      notifications.add(error instanceof Error ? error.message : String(error), 'error');
      return;
    }

    let queuedAny = false;
    for (const info of infos) {
      // Skip files that are already queued or running.
      const active = jobs.some(
        (job) =>
          job.path === info.path && (job.status === 'working' || job.status === 'queued')
      );
      if (active) continue;

      const job: ShrinkJob = {
        id: crypto.randomUUID(),
        runId: null,
        path: info.path,
        name: info.name,
        sizeBytes: info.size_bytes,
        quality: defaultQuality,
        shrinkable: !info.is_dir && info.is_epub,
        status: 'queued',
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
      if (job.status === 'queued') queuedAny = true;
    }
    if (queuedAny) startQueued();
  }

  /** Start waiting rows while fewer than MAX_CONCURRENT_BOOKS are running. */
  function startQueued() {
    while (activeRuns.size < MAX_CONCURRENT_BOOKS) {
      const next = jobs.find((job) => job.status === 'queued');
      if (!next) return;
      const runId = crypto.randomUUID();
      activeRuns.add(runId);
      next.status = 'working';
      next.runId = runId;
      void runJob(next.id, runId);
    }
  }

  async function runJob(jobId: string, runId: string) {
    const job = jobs.find((candidate) => candidate.id === jobId);
    if (!job) return;
    try {
      const outcome = await TauriService.shrinkEpubFile(runId, job.path, job.quality);
      const current = jobs.find((candidate) => candidate.id === jobId);
      // Ignore a late result from an older run of this row.
      if (!current || current.runId !== runId) return;
      current.outcome = outcome;
      current.error = null;
      current.status = 'done';
      current.runId = null;
      current.progress = null;
    } catch (error) {
      const current = jobs.find((candidate) => candidate.id === jobId);
      // The row was removed, or a newer run took over: ignore this result.
      if (!current || current.runId !== runId) return;
      if (current.status === 'stopping') {
        current.status = 'stopped';
        current.runId = null;
        current.progress = null;
        current.outcome = null;
        current.error = null;
        return;
      }
      current.error = error instanceof Error ? error.message : String(error);
      current.status = 'error';
      current.runId = null;
      current.progress = null;
      notifications.add(`${current.name}: ${current.error}`, 'error');
    } finally {
      const current = jobs.find((candidate) => candidate.id === jobId);
      if (current && current.runId === runId) current.progress = null;
      activeRuns.delete(runId);
      startQueued();
    }
  }

  /** Stop just this book's run; the row stays so it can be started again. */
  function cancelJob(job: ShrinkJob) {
    if (job.status !== 'working' || !job.runId) return;
    const runId = job.runId;
    job.status = 'stopping';
    void TauriService.cancelShrink(runId)
      .then(() => {})
      .catch((error) => {
        if (job.status === 'stopping' && job.runId === runId) {
          job.status = 'working';
          notifications.add(error instanceof Error ? error.message : String(error), 'error');
        }
      });
  }

  /** A finished row's quality was changed: shrink that book again at the new
   *  tier. The previous output stays on disk (nothing is ever deleted); the
   *  row shows the newest result. */
  function reshrink(job: ShrinkJob) {
    if (
      !job.shrinkable ||
      job.status === 'working' ||
      job.status === 'stopping' ||
      job.status === 'queued'
    )
      return;
    job.status = 'queued';
    job.runId = null;
    job.outcome = null;
    job.error = null;
    job.progress = null;
    startQueued();
  }

  function removeJob(jobId: string) {
    const job = jobs.find((candidate) => candidate.id === jobId);
    if (!job) return;
    if (job.runId) {
      void TauriService.cancelShrink(job.runId).catch(() => {});
    }
    jobs = jobs.filter((candidate) => candidate.id !== jobId);
  }

  function stopAll() {
    for (const job of jobs) {
      if (job.status === 'working') {
        if (job.runId) {
          void TauriService.cancelShrink(job.runId).catch(() => {});
        }
        job.status = 'stopping';
      } else if (job.status === 'queued') {
        job.status = 'stopped';
        job.runId = null;
        job.progress = null;
        job.outcome = null;
        job.error = null;
      }
    }
  }

  function clearFinished() {
    jobs = jobs.filter(
      (job) => job.status === 'working' || job.status === 'stopping' || job.status === 'queued'
    );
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
  <p class="sr-only" role="status" aria-live="polite" aria-atomic="true">{statusSummary}</p>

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
    <main class="content">
      {#if jobs.length === 0}
        <div class="empty-state">
          <div class="arrow" aria-hidden="true">⇩</div>
          <p class="headline">Bring out your EPUBs!</p>
          <p class="subline">Drop .epub files anywhere in this window, or</p>
          <Button onclick={chooseFiles}>Choose Files…</Button>
        </div>
      {:else}
        <ul class="file-list">
          {#each jobs as job (job.id)}
            <li class="file-row" class:failed={job.status === 'error'}>
              <span class="file-icon"><ArchiveFileIcon size={28} alt="" /></span>
              <span class="texts">
                <span class="file-name" title={job.path}>{job.name}</span>
                {#if job.status === 'working' || job.status === 'stopping'}
                  <span class="working">
                    <ProgressBar
                      value={job.progress ? job.progress.index + 1 : 0}
                      max={job.progress ? job.progress.total : 1}
                      height={10}
                      indeterminate={!job.progress}
                      ariaLabel={job.status === 'stopping'
                        ? `Stopping ${job.name}`
                        : `Shrinking ${job.name}`}
                    />
                    <span class="meta">
                      {job.status === 'stopping'
                        ? 'Stopping…'
                        : job.progress
                          ? job.progress.entry_name
                          : 'Starting…'}
                    </span>
                  </span>
                {:else if job.status === 'queued'}
                  <span class="meta">Waiting…</span>
                {:else if job.status === 'stopped'}
                  <span class="meta">Stopped</span>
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
                      disabled={job.status === 'working' ||
                        job.status === 'stopping' ||
                        job.status === 'queued'}
                      title="Quality for this book — changing it shrinks it again"
                      onchange={() => reshrink(job)}
                    />
                  </span>
                {/if}
                {#if job.status === 'working' || job.status === 'stopping'}
                  <Button onclick={() => cancelJob(job)} disabled={job.status === 'stopping'}>
                    {job.status === 'stopping' ? 'Stopping…' : 'Cancel'}
                  </Button>
                {/if}
                {#if job.status === 'stopped'}
                  <Button onclick={() => reshrink(job)}>Shrink</Button>
                {/if}
                {#if job.status === 'done'}
                  <Button onclick={() => revealOutput(job)}>Show</Button>
                {/if}
                <Button variant="icon" onclick={() => removeJob(job.id)} title="Remove from list">
                  <TrashIcon size={16} alt="Remove" />
                </Button>
              </span>
            </li>
          {/each}
        </ul>
        <div class="list-actions">
          <Button onclick={chooseFiles}>Add Files…</Button>
          <Button onclick={clearFinished} disabled={!hasFinishedJobs}>
            Clear Finished
          </Button>
          {#if hasActiveJobs}
            <Button onclick={stopAll} title="Stop all running books">Stop</Button>
          {/if}
        </div>
      {/if}
    </main>

    <footer class="settings-bar">
      <Button onclick={() => (settingsOpen = true)}>Settings…</Button>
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

  .sr-only {
    position: absolute;
    width: 1px;
    height: 1px;
    margin: -1px;
    padding: 0;
    overflow: hidden;
    clip: rect(0, 0, 0, 0);
    white-space: nowrap;
    border: 0;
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
