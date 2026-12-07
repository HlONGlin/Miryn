import { useEffect, useId, useRef, type ReactNode } from 'react';
import { X } from 'lucide-react';
import { MobileSheetHandle } from './MobileSheetHandle';

export function MobileSheet({ title, onClose, children, className = '' }: {
  title: string; onClose: () => void; children: ReactNode; className?: string;
}) {
  const dialog = useRef<HTMLDialogElement>(null);
  const titleId = useId();
  useEffect(() => { if (!dialog.current?.open) dialog.current?.showModal(); }, []);

  return <dialog ref={dialog} className={`cmd-modal bridge-dialog android-subpage-sheet ${className}`} aria-labelledby={titleId}
    onCancel={(event) => { event.preventDefault(); onClose(); }}
    onClick={(event) => { if (event.target === event.currentTarget) onClose(); }}>
    <MobileSheetHandle onDismiss={onClose} />
    <header className="cmd-head">
      <h2 id={titleId} className="setting-title bridge-heading">{title}</h2>
      <button type="button" className="close-icon-btn" aria-label="关闭" onClick={onClose}><X size={18} /></button>
    </header>
    <div className="bridge-body">{children}</div>
  </dialog>;
}
