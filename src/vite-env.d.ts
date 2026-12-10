/// <reference types="vite/client" />

declare module '*.vue' {
  import type { DefineComponent } from 'vue';

  const component: DefineComponent<Record<string, unknown>, Record<string, unknown>, unknown>;
  export default component;
}

declare module 'virtual:uno.css';

// 独立仓不带 vendor SDK 源码；vite 构建时由 vite.config.ts 的 sdkDialogFallback
// 提供运行时空实现。这里补类型声明让 vue-tsc 在没有 vendor 时也能通过类型检查。
declare module 'otools-plugin-sdk/dialog' {
  export function pickDirectory(options?: unknown): Promise<string | null>;
  export function pickFile(options?: unknown): Promise<string | null>;
  export function open(options?: unknown): Promise<string | string[] | null>;
  export function save(options?: unknown): Promise<string | null>;
  export function message(options?: unknown): Promise<void>;
  export function confirm(options?: unknown): Promise<boolean>;
  export function ask(options?: unknown): Promise<boolean>;
}
declare module 'otools-plugin-sdk/host-file-tree' {
  export function pickFromHostTree(options?: unknown): Promise<{
    kind: string;
    source: string;
    paths: string[];
    names: string[];
  }>;
  export function browseHostDir(options?: unknown): Promise<unknown>;
  export function listHostDir(options?: unknown): Promise<unknown[]>;
  export function readHostFile(options?: unknown): Promise<unknown>;
}
