import { useEffect, useState } from "react";
import type { Dispatch, SetStateAction } from "react";
import Icon from "../Icon";
import type { AiConfig } from "../../types";
import type { AiSaveStatus } from "./useAiSettings";

type Props = {
  aiConfig: AiConfig;
  setAiConfig: Dispatch<SetStateAction<AiConfig>>;
  showApiKey: boolean;
  setShowApiKey: Dispatch<SetStateAction<boolean>>;
  aiSaveStatus: AiSaveStatus;
  handleSaveAiConfig: () => Promise<void>;
};

/** AI 配置页签。 */
export default function AiSettingsPanel({
  aiConfig,
  setAiConfig,
  showApiKey,
  setShowApiKey,
  aiSaveStatus,
  handleSaveAiConfig,
}: Props) {
  // 输出上限用字符串草稿：清空输入时保留空串便于继续输入，而不是立即回显 0
  const [maxTokensDraft, setMaxTokensDraft] = useState(String(aiConfig.max_tokens));
  useEffect(() => {
    // 外部配置变化（加载/重置）时同步草稿；本地清空时 Number("") === 0 不会把空串覆盖成 "0"
    if (Number(maxTokensDraft) !== aiConfig.max_tokens) {
      setMaxTokensDraft(String(aiConfig.max_tokens));
    }
  }, [aiConfig.max_tokens, maxTokensDraft]);

  const parseMaxTokens = (raw: string): number => {
    const value = Math.floor(Number(raw));
    return raw.trim() !== "" && Number.isFinite(value) && value > 0
      ? Math.min(value, 1_000_000)
      : 0;
  };

  return (
    <>
      <h2 className="settings-panel-title">AI 配置</h2>
      <div className="settings-item">
        <label className="settings-label" htmlFor="settings-api-type">
          API 类型
        </label>
        <select
          id="settings-api-type"
          value={aiConfig.api_type}
          onChange={(e) => {
            const newType = e.target.value;
            setAiConfig((prev) => {
              const updated = { ...prev, api_type: newType };
              if (newType === "openai" && prev.base_url === "https://api.anthropic.com") {
                updated.base_url = "https://api.openai.com";
              } else if (newType === "anthropic" && prev.base_url === "https://api.openai.com") {
                updated.base_url = "https://api.anthropic.com";
              }
              return updated;
            });
          }}
          className="settings-select"
        >
          <option value="anthropic">Anthropic</option>
          <option value="openai">OpenAI 兼容</option>
        </select>
      </div>
      <div className="settings-item">
        <label className="settings-label" htmlFor="settings-api-key">
          API Key
        </label>
        <div className="settings-input-group">
          <input
            id="settings-api-key"
            type={showApiKey ? "text" : "password"}
            value={aiConfig.api_key}
            onChange={(e) => setAiConfig({ ...aiConfig, api_key: e.target.value })}
            placeholder="输入 API Key"
            className="settings-input"
            autoComplete="off"
          />
          <button
            className="settings-toggle-btn"
            onClick={() => setShowApiKey(!showApiKey)}
            title={showApiKey ? "隐藏" : "显示"}
            aria-label={showApiKey ? "隐藏 API Key" : "显示 API Key"}
          >
            <Icon name={showApiKey ? "EyeOff" : "Eye"} size={16} />
          </button>
        </div>
      </div>
      <div className="settings-item">
        <label className="settings-label" htmlFor="settings-base-url">
          Base URL
        </label>
        <input
          id="settings-base-url"
          type="text"
          value={aiConfig.base_url}
          onChange={(e) => setAiConfig({ ...aiConfig, base_url: e.target.value })}
          placeholder="https://api.anthropic.com"
          className="settings-input"
        />
      </div>
      <div className="settings-item">
        <label className="settings-label" htmlFor="settings-model">
          Model
        </label>
        <input
          id="settings-model"
          type="text"
          value={aiConfig.model}
          onChange={(e) => setAiConfig({ ...aiConfig, model: e.target.value })}
          placeholder="claude-sonnet-5"
          className="settings-input"
        />
      </div>
      <div className="settings-item">
        <label className="settings-label" htmlFor="settings-max-tokens">
          输出上限（token）
        </label>
        <input
          id="settings-max-tokens"
          type="number"
          min={0}
          max={1000000}
          step={256}
          value={maxTokensDraft}
          onChange={(e) => {
            const raw = e.target.value;
            setMaxTokensDraft(raw);
            // 0 = 自动按输入长度估算；非法/超界输入收敛到合法范围，避免提交后保存失败
            setAiConfig({
              ...aiConfig,
              max_tokens: parseMaxTokens(raw),
            });
          }}
          onBlur={() => setMaxTokensDraft(String(aiConfig.max_tokens))}
          className="settings-input"
        />
        <p className="settings-hint">
          0 表示自动：按选中文本长度估算（OpenAI 兼容服务交给服务端决定）。
          翻译长文被截断时可在此调大，注意不要超过模型自身的最大输出。
        </p>
      </div>
      <div className="settings-item">
        <button
          className="settings-save-btn"
          onClick={handleSaveAiConfig}
          disabled={aiSaveStatus === "saving"}
          aria-busy={aiSaveStatus === "saving" || undefined}
        >
          {aiSaveStatus === "saving" && (
            <>
              <Icon name="Loader2" size={14} className="settings-save-spinner" /> 保存中...
            </>
          )}
          {aiSaveStatus === "idle" && "保存"}
          {aiSaveStatus === "saved" && (
            <>
              <Icon name="Check" size={14} /> 已保存
            </>
          )}
          {aiSaveStatus === "error" && (
            <>
              <Icon name="X" size={14} /> 保存失败
            </>
          )}
        </button>
      </div>
    </>
  );
}
