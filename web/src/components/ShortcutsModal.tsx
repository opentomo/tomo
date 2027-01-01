import { forwardRef, useImperativeHandle, useRef } from 'react';
import { WORKSTATION_SHORTCUTS } from '../cornerstone/workstationShortcuts';
import { useDialogBackdropFallback } from './dialogUtils';

export interface ShortcutsModalHandle {
  open: () => void;
  isOpen: () => boolean;
  close: () => void;
}

export const ShortcutsModal = forwardRef<ShortcutsModalHandle>(function ShortcutsModal(_props, ref) {
  const shortcutsDialogRef = useRef<HTMLDialogElement | null>(null);
  useDialogBackdropFallback(shortcutsDialogRef);

  useImperativeHandle(ref, () => ({
    open: () => shortcutsDialogRef.current?.showModal(),
    isOpen: () => Boolean(shortcutsDialogRef.current?.open),
    close: () => shortcutsDialogRef.current?.close(),
  }));

  return (
      <dialog
        ref={shortcutsDialogRef}
        closedby="any"
        className="modal-dialog shortcuts-dialog"
        aria-labelledby="shortcuts-dialog-title"
      >
        <div className="dialog-form">
          <h2 id="shortcuts-dialog-title">Keyboard Shortcuts</h2>
          <p className="dialog-help">
            Single-key shortcuts apply when the cursor is outside text inputs and dialogs.
          </p>
          <ul className="shortcuts-list">
            {WORKSTATION_SHORTCUTS.map((entry) => (
              <li key={entry.label} className="shortcut-row">
                <span className="shortcut-keys">
                  {entry.keys.map((k, idx) =>
                    k === '–' ? (
                      <span key={`${entry.label}-${idx}`} className="shortcut-sep" aria-hidden="true">
                        –
                      </span>
                    ) : (
                      <kbd key={`${entry.label}-${k}`} className="shortcut-kbd">
                        {k}
                      </kbd>
                    ),
                  )}
                </span>
                <span className="shortcut-label">{entry.label}</span>
                <span className="shortcut-scope">{entry.scope}</span>
              </li>
            ))}
          </ul>
          <div className="dialog-actions">
            <button
              type="button"
              className="btn btn-primary"
              onClick={() => shortcutsDialogRef.current?.close()}
            >
              Close
            </button>
          </div>
        </div>
      </dialog>

  );
});
