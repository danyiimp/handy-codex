import type { TFunction } from "i18next";
import { catalog } from "@handy-computer/models";
import type { ModelInfo } from "@/bindings";
import { repoIdOf } from "@/lib/models/retired";
import {
  getTranslatedModelDescription,
  getTranslatedModelName,
} from "@/lib/utils/modelTranslation";
import type { TableModel } from "./context";

// Remote providers share the model list but have no file to download, size or
// delete. The ids are the backend's (`is_remote_model_id`).
const REMOTE_MODEL_IDS = new Set([
  "codex-chatgpt-asr",
  "openai-gpt-transcribe",
  "openai-gpt-live-transcribe",
]);

export const isRemoteModel = (model: ModelInfo): boolean =>
  REMOTE_MODEL_IDS.has(model.id);

// Legacy (Url-sourced .bin) models still run from disk but aren't offered.
export const isLegacyModel = (model: ModelInfo): boolean =>
  !isRemoteModel(model) &&
  typeof model.source === "object" &&
  "Url" in model.source;

// Extract a GGUF quantization label from a filename, if present (e.g. "Q8_0").
const quantOf = (filename: string): string | null => {
  const match = filename.match(
    /[._-](IQ\d+_\w+|Q\d+(?:_\w+)?|F16|BF16|F32)\.gguf$/i,
  );
  return match ? match[1].toUpperCase() : null;
};

const CATALOG_BY_REPO = new Map(
  catalog.models
    .filter((m) => m.role === "asr")
    .map((m) => [m.repository, m] as const),
);

/** An app model as the table shows it, joined to its catalog entry by repo. */
export const toTableModel = (info: ModelInfo, t: TFunction): TableModel => {
  const repo = repoIdOf(info);
  const model = info.is_custom || !repo ? undefined : CATALOG_BY_REPO.get(repo);
  return {
    id: info.id,
    name: getTranslatedModelName(info, t),
    description: getTranslatedModelDescription(info, t),
    languages: info.supported_languages,
    streaming: info.supports_streaming,
    translate: info.supports_translation,
    sizeMb: Number(info.size_mb),
    // The file's own, so a different quant found on disk says so.
    quant: quantOf(info.filename) ?? model?.quant ?? null,
    kind: isRemoteModel(info)
      ? "remote"
      : info.is_custom
        ? "custom"
        : isLegacyModel(info)
          ? "legacy"
          : model?.curated
            ? "curated"
            : "catalog",
    model,
  };
};
