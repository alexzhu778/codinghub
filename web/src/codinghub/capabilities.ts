import { useSyncExternalStore } from 'react';

export interface BackendCapabilities {
  session_history?: boolean;
  side_question?: boolean;
  omp_btw?: boolean;
  omo_tasks?: boolean;
}

export type BackendCapabilityKey = keyof BackendCapabilities;

let currentCapabilities: BackendCapabilities = {};
const listeners = new Set<() => void>();

export function setBackendCapabilities(caps: BackendCapabilities | null | undefined): void {
  const next: BackendCapabilities = caps && typeof caps === 'object' ? { ...caps } : {};
  if (
    currentCapabilities.session_history === next.session_history
    && currentCapabilities.side_question === next.side_question
    && currentCapabilities.omp_btw === next.omp_btw
    && currentCapabilities.omo_tasks === next.omo_tasks
  ) {
    return;
  }
  currentCapabilities = next;
  for (const fn of listeners) fn();
}

export function isBackendCapabilitySupported(key: BackendCapabilityKey): boolean {
  return currentCapabilities[key] !== false;
}

function subscribe(listener: () => void): () => void {
  listeners.add(listener);
  return () => { listeners.delete(listener); };
}

export function useBackendCapability(key: BackendCapabilityKey): boolean {
  return useSyncExternalStore(
    subscribe,
    () => isBackendCapabilitySupported(key),
    () => true,
  );
}
