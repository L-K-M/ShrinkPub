function isMacPlatform(): boolean {
  if (typeof navigator === 'undefined') return false;
  if (navigator.platform) {
    return /Mac|iPhone|iPad|iPod/.test(navigator.platform);
  }
  return /Macintosh|Mac OS X/.test(navigator.userAgent);
}

export const SHORTCUTS = isMacPlatform()
  ? { open: '⌘O', settings: '⌘,', remove: '⌫' }
  : { open: 'Ctrl+O', settings: 'Ctrl+,', remove: 'Delete' };
