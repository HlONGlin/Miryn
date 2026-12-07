import { useEffect, useRef, useState } from 'react';
import { bridge, errorText, isNative, type IncomingConnection } from '../lib/tauriBridge';
import { useMirynStore } from '../stores/useMirynStore';

export function IncomingApprovalModal() {
  const locked = useMirynStore((state) => state.lockState.locked);
  const [queue, setQueue] = useState<IncomingConnection[]>([]);
  useEffect(() => {
    if (!isNative || locked) { setQueue([]); return; }
    let active = true;
    const dispose: (() => void)[] = [];
    const resolved = new Set<string>();
    let loaded = false;
    const enqueue = (request: IncomingConnection) => {
      if (!active || useMirynStore.getState().lockState.locked || resolved.has(request.requestId)) return;
      useMirynStore.setState({ keyboardLocked: false, cmdOpen: false, drawerOpen: false });
      setQueue((entries) => entries.some((entry) => entry.requestId === request.requestId) ? entries : [...entries, request]);
    };
    const settle = (requestId: string) => {
      if (!active) return;
      if (!loaded) resolved.add(requestId);
      setQueue((entries) => entries.filter((entry) => entry.requestId !== requestId));
    };
    void (async () => {
      const stopResolved = await bridge.incomingResolved(settle);
      if (!active) { stopResolved(); return; }
      dispose.push(stopResolved);
      const stopIncoming = await bridge.incomingRequest(enqueue);
      if (!active) { stopIncoming(); return; }
      dispose.push(stopIncoming);
      (await bridge.pendingIncoming()).forEach(enqueue);
      loaded = true;
      resolved.clear();
    })().catch((error) => {
      if (active && !useMirynStore.getState().lockState.locked) useMirynStore.getState().notify(errorText(error));
    });
    return () => { active = false; dispose.forEach((stop) => stop()); };
  }, [locked]);

  const request = queue[0];
  return !locked && request && <ApprovalForm key={request.requestId} request={request}
    close={() => setQueue((entries) => entries.filter((entry) => entry.requestId !== request.requestId))} />;
}

function ApprovalForm({ request, close }: { request: IncomingConnection; close: () => void }) {
  const dialog = useRef<HTMLDialogElement>(null);
  const [sending, setSending] = useState(false);
  useEffect(() => {
    const element = dialog.current;
    element?.showModal();
    return () => element?.close();
  }, []);
  async function respond(accept: boolean) {
    if (sending) return;
    setSending(true);
    try { await bridge.respondIncoming(request.requestId, accept); }
    catch (error) { useMirynStore.getState().notify(errorText(error)); }
    finally { close(); }
  }
  return <dialog className="cmd-modal bridge-dialog incoming-approval" ref={dialog} aria-labelledby="incoming-title"
    onCancel={(event) => { event.preventDefault(); void respond(false); }}>
    <div className="cmd-head">
      <h2 className="setting-title" id="incoming-title">来访连接请求</h2>
    </div>
    <div className="bridge-body">
      <p>设备 <strong>{request.callerName || request.callerDeviceId}</strong> <span className="mono">({request.callerDeviceId})</span> 正在通过 {request.routeLabel} 请求连接本机。</p>
    </div>
    <div className="bridge-footer">
      <button type="button" className="btn btn-ghost" autoFocus disabled={sending} onClick={() => void respond(false)}>拒绝</button>
      <button type="button" className="btn btn-primary" disabled={sending} onClick={() => void respond(true)}>同意连接</button>
    </div>
  </dialog>;
}
