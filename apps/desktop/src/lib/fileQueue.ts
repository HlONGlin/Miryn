export type TransferStatus = 'queued' | 'active' | 'verifying' | 'cancelling' | 'cancelled' | 'failed' | 'complete';

export interface Transfer {
  id: string;
  name: string;
  status: TransferStatus;
  percent: number;
  savedPath?: string;
  error?: string;
  retryable: boolean;
}

type Progress = (sent: number, total: number) => void;
type Work = (signal: AbortSignal, progress: Progress) => Promise<string>;
type Job = { item: Transfer; work?: Work; cleanup?: () => void };

export class FileQueue {
  private jobs: Job[] = [];
  private batching = false;
  private running?: { job: Job; controller: AbortController };

  constructor(private publish: (items: Transfer[]) => void) {}

  private emit() {
    this.publish(this.jobs.map(({ item }) => ({ ...item })));
  }

  // A multi-select or native drop should publish a single initial snapshot.
  batch(add: () => void) {
    this.batching = true;
    try { add(); }
    finally {
      this.batching = false;
      this.emit();
      void this.drain();
    }
  }

  enqueue(name: string, work: Work, cleanup?: () => void) {
    const item: Transfer = {
      id: crypto.randomUUID(), name, status: 'queued', percent: 0, retryable: !cleanup,
    };
    this.jobs.push({ item, work, cleanup });
    if (!this.batching) {
      this.emit();
      void this.drain();
    }
    return item.id;
  }

  cancel(id: string) {
    const job = this.jobs.find(({ item }) => item.id === id);
    if (!job) return;
    if (job.item.status === 'queued') {
      job.item.status = 'cancelled';
      this.release(job);
    } else if (this.running?.job === job) {
      job.item.status = 'cancelling';
      this.running.controller.abort();
    }
    this.emit();
  }

  retry(id: string) {
    const job = this.jobs.find(({ item }) => item.id === id);
    if (!job?.work || !['failed', 'cancelled'].includes(job.item.status)) return;
    this.jobs = [...this.jobs.filter(entry => entry !== job), job];
    job.item = { ...job.item, status: 'queued', percent: 0, error: undefined };
    this.emit();
    void this.drain();
  }

  private release(job: Job) {
    job.cleanup?.();
    job.cleanup = undefined;
    if (!job.item.retryable || job.item.status === 'complete') job.work = undefined;
  }

  dismissFinished() {
    this.jobs = this.jobs.filter(({ item }) => !['complete', 'failed', 'cancelled'].includes(item.status));
    this.emit();
  }

  clear() {
    this.running?.controller.abort();
    for (const job of this.jobs) this.release(job);
    this.jobs = [];
    this.emit();
  }

  private async drain() {
    if (this.running) return;
    for (;;) {
      const job = this.jobs.find(({ item }) => item.status === 'queued');
      if (!job?.work) return;
      const controller = new AbortController();
      const { signal } = controller;
      this.running = { job, controller };
      const { item } = job;
      item.status = 'active';
      this.emit();
      try {
        item.savedPath = await job.work(signal, (sent, total) => {
          if (signal.aborted || this.running?.controller !== controller) return;
          const percent = total > 0 ? Math.min(99, Math.floor(sent / total * 100)) : 99;
          const status = sent >= total ? 'verifying' : 'active';
          if (item.percent === percent && item.status === status) return;
          item.percent = percent;
          item.status = status;
          this.emit();
        });
        // A receipt wins if cancellation raced a completed commit.
        item.status = 'complete';
        item.percent = 100;
      } catch (error) {
        item.status = signal.aborted ? 'cancelled' : 'failed';
        if (!signal.aborted) item.error = error instanceof Error ? error.message : String(error);
      } finally {
        this.release(job);
        this.running = undefined;
        this.emit();
      }
    }
  }
}
