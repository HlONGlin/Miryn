export const FRAME_KIND_BLACK = 0;
export const FRAME_KIND_JPEG = 1;
export const FRAME_KIND_RGBA = 2;
export const FRAME_KIND_H264_KEY = 3;
export const FRAME_KIND_H264_DELTA = 4;

export function supportsWebCodecsH264(): boolean {
  return typeof window !== 'undefined' && typeof (window as unknown as { VideoDecoder?: unknown }).VideoDecoder === 'function';
}

function parseAvcCodecFromAnnexB(data: Uint8Array): string {
  for (let i = 0; i + 7 < data.length; i++) {
    const start4 = data[i] === 0 && data[i + 1] === 0 && data[i + 2] === 0 && data[i + 3] === 1;
    const start3 = !start4 && data[i] === 0 && data[i + 1] === 0 && data[i + 2] === 1;
    if (!start4 && !start3) continue;
    const nalStart = i + (start4 ? 4 : 3);
    if ((data[nalStart] & 0x1f) === 7 && nalStart + 3 < data.length) {
      const hex = (b: number) => b.toString(16).padStart(2, '0').toUpperCase();
      return `avc1.${hex(data[nalStart + 1])}${hex(data[nalStart + 2])}${hex(data[nalStart + 3])}`;
    }
  }
  return 'avc1.42E028';
}

export interface VideoRendererCallbacks {
  onDecoded?: (decodeMs: number, width: number, height: number) => void;
  onNeedKeyframe?: () => void;
  onError?: (message: string) => void;
}

export class CanvasVideoRenderer {
  private canvas: HTMLCanvasElement;
  private ctx: CanvasRenderingContext2D;
  private cb: VideoRendererCallbacks;
  private decoder: VideoDecoder | null = null;
  private decoderCodec = '';
  private decoderWidth = 0;
  private decoderHeight = 0;
  private awaitingKey = true;
  private lastKeyReq = 0;
  private timestampUs = 0;
  private jpegBusy = false;
  private pendingJpeg: ArrayBuffer | null = null;
  private disposed = false;

  constructor(canvas: HTMLCanvasElement, ctx: CanvasRenderingContext2D, cb: VideoRendererCallbacks = {}) {
    this.canvas = canvas;
    this.ctx = ctx;
    this.cb = cb;
  }

  private sizeCanvas(width: number, height: number) {
    if (this.canvas.width !== width) {
      this.canvas.width = width;
      this.canvas.style.setProperty('--frame-width', `${width}px`);
    }
    if (this.canvas.height !== height) {
      this.canvas.height = height;
      this.canvas.style.setProperty('--frame-height', `${height}px`);
    }
  }

  private requestKeyframe() {
    const now = performance.now();
    if (now - this.lastKeyReq > 900) {
      this.lastKeyReq = now;
      this.cb.onNeedKeyframe?.();
    }
  }

  private closeDecoder() {
    if (this.decoder) {
      try {
        if (this.decoder.state !== 'closed') this.decoder.close();
      } catch { /* ignore */ }
      this.decoder = null;
    }
    this.decoderCodec = '';
    this.awaitingKey = true;
  }

  private ensureDecoder(codec: string, width: number, height: number): VideoDecoder | null {
    if (!supportsWebCodecsH264()) return null;
    if (
      this.decoder &&
      this.decoder.state === 'configured' &&
      this.decoderCodec === codec &&
      this.decoderWidth === width &&
      this.decoderHeight === height
    ) {
      return this.decoder;
    }
    this.closeDecoder();
    try {
      const dec = new VideoDecoder({
        output: (frame: VideoFrame) => {
          try {
            if (!this.disposed) {
              const t0 = performance.now();
              const w = frame.displayWidth || width;
              const h = frame.displayHeight || height;
              this.sizeCanvas(w, h);
              this.ctx.drawImage(frame, 0, 0, w, h);
              this.cb.onDecoded?.(performance.now() - t0, w, h);
            }
          } finally {
            frame.close();
          }
        },
        error: (err: DOMException) => {
          this.closeDecoder();
          this.requestKeyframe();
          this.cb.onError?.(`H.264 硬件解码重置: ${err.message}`);
        },
      });
      dec.configure({
        codec,
        codedWidth: width,
        codedHeight: height,
        hardwareAcceleration: 'prefer-hardware',
        optimizeForLatency: true,
      });
      this.decoder = dec;
      this.decoderCodec = codec;
      this.decoderWidth = width;
      this.decoderHeight = height;
      this.awaitingKey = true;
      return dec;
    } catch (err) {
      this.cb.onError?.(`WebCodecs 初始化失败: ${err instanceof Error ? err.message : String(err)}`);
      return null;
    }
  }

  pushFrame(buffer: ArrayBuffer) {
    if (this.disposed || buffer.byteLength < 9) return;
    const view = new DataView(buffer);
    const width = view.getUint32(0, true);
    const height = view.getUint32(4, true);
    const kind = view.getUint8(8);
    if (!width || !height) return;

    if (kind === FRAME_KIND_BLACK) {
      this.sizeCanvas(width, height);
      this.ctx.clearRect(0, 0, width, height);
      return;
    }

    if (kind === FRAME_KIND_RGBA) {
      if (buffer.byteLength === 9 + width * height * 4) {
        const t0 = performance.now();
        this.sizeCanvas(width, height);
        this.ctx.putImageData(new ImageData(new Uint8ClampedArray(buffer, 9), width, height), 0, 0);
        this.cb.onDecoded?.(performance.now() - t0, width, height);
      }
      return;
    }

    if (kind === FRAME_KIND_JPEG) {
      this.pendingJpeg = buffer;
      if (!this.jpegBusy) void this.drainJpeg();
      return;
    }

    if (kind === FRAME_KIND_H264_KEY || kind === FRAME_KIND_H264_DELTA) {
      const isKey = kind === FRAME_KIND_H264_KEY;
      const payload = new Uint8Array(buffer, 9);
      if (payload.byteLength === 0) return;

      if (isKey) {
        const codec = parseAvcCodecFromAnnexB(payload);
        const dec = this.ensureDecoder(codec, width, height);
        if (!dec) return;
        this.awaitingKey = false;
      } else if (this.awaitingKey || !this.decoder || this.decoder.state !== 'configured') {
        this.requestKeyframe();
        return;
      }

      const dec = this.decoder;
      if (!dec || dec.state !== 'configured') return;
      // Drop non-keyframes if GPU queue backs up to keep ultra-low latency
      if (!isKey && dec.decodeQueueSize > 2) return;

      try {
        this.timestampUs += 8333;
        dec.decode(new EncodedVideoChunk({
          type: isKey ? 'key' : 'delta',
          timestamp: this.timestampUs,
          data: payload,
        }));
      } catch {
        this.closeDecoder();
        this.requestKeyframe();
      }
    }
  }

  private async drainJpeg() {
    this.jpegBusy = true;
    try {
      while (!this.disposed && this.pendingJpeg) {
        const buffer = this.pendingJpeg;
        this.pendingJpeg = null;
        const view = new DataView(buffer);
        const width = view.getUint32(0, true);
        const height = view.getUint32(4, true);
        const t0 = performance.now();
        const bitmap = await createImageBitmap(new Blob([buffer.slice(9)], { type: 'image/jpeg' }));
        try {
          if (!this.disposed) {
            this.sizeCanvas(width, height);
            this.ctx.drawImage(bitmap, 0, 0, width, height);
            this.cb.onDecoded?.(performance.now() - t0, width, height);
          }
        } finally {
          bitmap.close();
        }
      }
    } catch (err) {
      if (!this.disposed) this.cb.onError?.(err instanceof Error ? err.message : String(err));
    } finally {
      this.jpegBusy = false;
    }
  }

  dispose() {
    this.disposed = true;
    this.pendingJpeg = null;
    this.closeDecoder();
  }
}
