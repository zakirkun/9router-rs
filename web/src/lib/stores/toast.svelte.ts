export interface ToastItem {
  id: number;
  kind: 'success' | 'error' | 'info';
  message: string;
}

class ToastStore {
  items = $state<ToastItem[]>([]);
  private nextId = 1;

  push(message: string, kind: ToastItem['kind'] = 'info', durationMs = 3600) {
    const id = this.nextId++;
    this.items = [...this.items, { id, kind, message }];
    if (durationMs > 0) {
      setTimeout(() => this.dismiss(id), durationMs);
    }
  }

  success(message: string) {
    this.push(message, 'success');
  }

  error(message: string) {
    this.push(message, 'error', 5200);
  }

  info(message: string) {
    this.push(message, 'info');
  }

  dismiss(id: number) {
    this.items = this.items.filter((t) => t.id !== id);
  }
}

export const toasts = new ToastStore();
