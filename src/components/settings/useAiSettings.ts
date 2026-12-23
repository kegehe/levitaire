import { useCallback, useState } from "react";
import { invoke } from "@tauri-apps/api/core";
import type { AiConfig } from "../../types";

export type AiSaveStatus = "idle" | "saving" | "saved" | "error";

const DEFAULT_AI_CONFIG: AiConfig = {
  api_key: "",
  base_url: "https://api.anthropic.com",
  model: "claude-sonnet-5",
  api_type: "anthropic",
  max_tokens: 0,
};

/** AI 配置页签的状态、懒加载与保存逻辑。 */
export function useAiSettings() {
  const [aiConfig, setAiConfig] = useState<AiConfig>(DEFAULT_AI_CONFIG);
  const [showApiKey, setShowApiKey] = useState(false);
  const [aiSaveStatus, setAiSaveStatus] = useState<AiSaveStatus>("idle");

  const loadAiConfig = useCallback(() => {
    invoke<AiConfig>("get_ai_config")
      .then((config) => setAiConfig(config))
      .catch((err) => console.error("Failed to load AI config:", err));
  }, []);

  const handleSaveAiConfig = useCallback(async () => {
    setAiSaveStatus("saving");
    try {
      await invoke("update_ai_config", { newConfig: aiConfig });
      setAiSaveStatus("saved");
      setTimeout(() => setAiSaveStatus("idle"), 2000);
    } catch (err) {
      console.error("Failed to save AI config:", err);
      setAiSaveStatus("error");
      setTimeout(() => setAiSaveStatus("idle"), 3000);
    }
  }, [aiConfig]);

  return {
    aiConfig,
    setAiConfig,
    showApiKey,
    setShowApiKey,
    aiSaveStatus,
    loadAiConfig,
    handleSaveAiConfig,
  };
}
