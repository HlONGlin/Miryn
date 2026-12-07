import { useRef } from 'react';
import { isAndroid } from '../lib/tauriBridge';

export function MobileSheetHandle({ onDismiss, disabled = false }: { onDismiss: () => void; disabled?: boolean }) {
  const start = useRef<{ id: number; y: number }>();
  if (!isAndroid) return null;
  return <button type="button" className="android-sheet-handle" aria-label="关闭面板" disabled={disabled}
    onClick={onDismiss}
    onPointerDown={(event) => {
      if (event.pointerType !== 'touch') return;
      start.current = { id: event.pointerId, y: event.clientY };
      event.currentTarget.setPointerCapture(event.pointerId);
    }}
    onPointerUp={(event) => {
      const gesture = start.current;
      start.current = undefined;
      if (gesture?.id === event.pointerId && event.clientY - gesture.y > 36) onDismiss();
    }}
    onPointerCancel={() => { start.current = undefined; }} />;
}
