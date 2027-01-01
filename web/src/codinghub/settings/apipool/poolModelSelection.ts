export interface PoolModelDetailLike {
  id: string;
  supportedEndpoints?: string[];
}

export function buildEditablePoolModels(
  savedModels: string[],
  modelDetails?: PoolModelDetailLike[] | null,
): string[] {
  const out: string[] = [];
  for (const d of modelDetails ?? []) {
    const id = d.id.trim();
    if (id !== "" && !out.includes(id)) out.push(id);
  }
  for (const raw of savedModels) {
    const id = raw.trim();
    if (id !== "" && !out.includes(id)) out.push(id);
  }
  return out;
}

export function mergeFetchedPoolModels(
  fetchedModels: string[],
  selectedModels: string[],
): { availableModels: string[]; staleModels: string[] } {
  const availableModels = [...fetchedModels];
  const staleModels: string[] = [];
  for (const model of selectedModels) {
    if (!availableModels.includes(model)) {
      availableModels.push(model);
      staleModels.push(model);
    }
  }
  return { availableModels, staleModels };
}

export function togglePoolModelSelection(
  selectedModels: string[],
  model: string,
  checked: boolean,
): string[] {
  if (checked) {
    return selectedModels.includes(model) ? selectedModels : [...selectedModels, model];
  }
  return selectedModels.filter((item) => item !== model);
}

export function selectAllPoolModels(availableModels: string[]): string[] {
  return [...availableModels];
}

export function deselectAllPoolModels(): string[] {
  return [];
}
