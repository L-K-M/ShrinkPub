/**
 * WebKit on macOS follows the system setting where Tab skips native buttons
 * unless they carry an explicit tabindex. Give every button a tab stop,
 * including ones added later (modal, notifications), and name the title-bar
 * window controls, which the shared TitleBar renders without labels.
 */
export function installKeyboardAccess(doc: Document = document): () => void {
  const enhance = (scope: ParentNode) => {
    const buttons =
      scope instanceof HTMLButtonElement
        ? [scope]
        : Array.from(scope.querySelectorAll<HTMLButtonElement>('button'));
    for (const button of buttons) {
      if (!button.hasAttribute('tabindex')) button.setAttribute('tabindex', '0');
    }
    const controls = scope.querySelectorAll<HTMLElement>('.close-box, .shade-box');
    for (const control of controls) {
      if (control.getAttribute('aria-label')) continue;
      const label = control.classList.contains('close-box') ? 'Close window' : 'Shade window';
      control.setAttribute('aria-label', label);
      control.setAttribute('title', label);
    }
  };

  enhance(doc);
  const observer = new MutationObserver((mutations) => {
    for (const mutation of mutations) {
      for (const node of mutation.addedNodes) {
        if (node instanceof Element) enhance(node);
      }
    }
  });
  observer.observe(doc.body, { childList: true, subtree: true });
  return () => observer.disconnect();
}
