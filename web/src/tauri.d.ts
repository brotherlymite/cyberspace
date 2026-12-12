// The globals the window uses: the Tauri 2 API (`withGlobalTauri: true`)
// and the xterm scripts that index.html loads before the modules.
// What Tauri hands over is `unknown` until wire.ts parses it.

import type { Terminal } from '@xterm/xterm';

declare global {
  interface TauriChannel {
    readonly id: number;
    onmessage: (message: unknown) => void;
  }

  interface TauriEvent {
    event: string;
    id: number;
    payload: unknown;
  }

  interface TauriGlobal {
    core: {
      invoke(cmd: string, args?: Record<string, unknown>): Promise<unknown>;
      Channel: new () => TauriChannel;
    };
    event: {
      listen(event: string, handler: (event: TauriEvent) => void): Promise<() => void>;
    };
  }

  interface Window {
    __TAURI__?: TauriGlobal;
    Terminal?: typeof Terminal;
  }
}
