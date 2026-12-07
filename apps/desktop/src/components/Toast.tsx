import { useMirynStore } from '../stores/useMirynStore';

export function Toast() {
  const toast = useMirynStore((state) => state.toast);
  return <div className={toast ? 'toast show' : 'toast'} role="status">
    <span className="dot online" /><span>{toast}</span>
  </div>;
}
