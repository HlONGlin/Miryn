import { useState } from 'react';
import { Keyboard, Play, X } from 'lucide-react';
import { loadMacros, runMacro, type MacroItem } from '../lib/macros';
import { errorText, isAndroid } from '../lib/tauriBridge';
import { touchFeedback } from '../lib/useMobileDesktopInput';
import { useMirynStore } from '../stores/useMirynStore';
import { MobileSheet } from './MobileSheet';

interface Props {
  deviceId: string;
  open: boolean;
  disabled: boolean;
  onClose: () => void;
}

export function MacroKeyboardSidebar({ deviceId, open, disabled, onClose }: Props) {
  const notify = useMirynStore((state) => state.notify);
  const [macros] = useState<MacroItem[]>(() => loadMacros());
  const [runningId, setRunningId] = useState<string | null>(null);
  const [feedback, setFeedback] = useState('');

  if (!open) return null;

  async function trigger(macro: MacroItem) {
    if (disabled || runningId) return;
    if (isAndroid) { touchFeedback(); setFeedback(''); }
    setRunningId(macro.id);
    try {
      await runMacro(deviceId, macro);
      const message = `已发送宏按键：${macro.label}`;
      if (isAndroid) setFeedback(message);
      else notify(message);
    } catch (error) {
      if (isAndroid) setFeedback(errorText(error));
      else notify(errorText(error));
    } finally {
      setRunningId(null);
    }
  }

  if (isAndroid) return <MobileSheet title="宏键盘" className="android-remote-sheet" onClose={onClose}>
    {disabled && <p className="macro-disabled-hint">当前会话无法发送按键。</p>}
    <div className="android-remote-macros">
      {macros.map((macro) => <button key={macro.id} type="button" className="macro-btn"
        disabled={disabled || runningId !== null} onClick={() => void trigger(macro)}>
        <span className="macro-btn-main">
          <strong>{macro.label}</strong>
          <span className="macro-keys mono">{macro.keys.join(' → ')}</span>
        </span>
        <Play size={15} />
      </button>)}
    </div>
    {feedback && <p className="macro-disabled-hint" role="status">{feedback}</p>}
  </MobileSheet>;

  return <aside className="macro-sidebar" aria-label="宏按键与云键盘">
    <header className="macro-sidebar-head">
      <span className="macro-sidebar-title"><Keyboard size={14} />宏按键 / 云键盘</span>
      <button type="button" className="close-icon-btn" aria-label="收起宏键盘" onClick={onClose}>
        <X size={14} />
      </button>
    </header>
    {disabled && <p className="macro-disabled-hint">当前为只读或隐私黑屏模式，已禁止发送按键。</p>}
    <div className="macro-list">
      {macros.map((macro) => <button
        key={macro.id}
        type="button"
        className="macro-btn"
        disabled={disabled || runningId !== null}
        onClick={() => void trigger(macro)}
      >
        <span className="macro-btn-main">
          <strong>{macro.label}</strong>
          <span className="macro-keys mono">{macro.keys.join(' → ')}</span>
        </span>
        <Play size={12} />
      </button>)}
    </div>
  </aside>;
}
