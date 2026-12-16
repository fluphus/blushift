import { useLayoutEffect, useRef, useState } from "react";
import { tr } from "../i18n/text.ts";
import { readAiChoice, aiProtocols, aiTarget, serviceProtocols, withAiModels, withoutSavedKey } from "../lib/chapterAi";
import type { AiChoice, AiService } from "../lib/chapterAi";
import { chapterAiModels, toErrorMessage } from "../lib/ipc";
import { chapterErrorCode, describeChapterOcrError } from "../lib/chapterOcr";
import type { ChapterAiProtocol } from "../lib/types";

interface Props {
  web: boolean;
  choice: AiChoice;
  locked: boolean;
  keyBusy: boolean;
  keyError: string | null;
  onKeyAction: (remove: boolean) => void;
  onChange: (value: AiChoice) => void;
}

export function ChapterAiSettings({ web, choice, locked, keyBusy, keyError, onKeyAction, onChange }: Props) {
  const { service, provider, model, models, manual, keyRef } = choice;
  const { baseUrl, apiKey, protocol } = provider;
  const target = aiTarget(provider);
  const [error, setError] = useState<string | null>(null);
  const [loading, setLoading] = useState(false);
  const request = useRef(0);

  // Closing settings or starting a different task must invalidate a pending list response.
  useLayoutEffect(() => {
    setLoading(false);
    return () => { request.current += 1; };
  }, [locked]);

  const update = (next: AiChoice) => {
    request.current += 1;
    setError(null);
    setLoading(false);
    onChange(next);
  };
  const list = async () => {
    if (loading || locked || !target) return;
    const seq = ++request.current;
    setError(null);
    setLoading(true);
    try {
      const result = await chapterAiModels(provider, keyRef);
      if (request.current === seq) update(withAiModels(choice, result));
    } catch (reason) {
      if (request.current === seq) {
        const raw = toErrorMessage(reason);
        if (keyRef && !apiKey && chapterErrorCode(raw) === "OCR_AI_KEY_MISSING") onChange(withoutSavedKey(choice));
        setError(raw);
      }
    } finally {
      if (request.current === seq) setLoading(false);
    }
  };
  const current = models.find((item) => item.id === model.trim());
  const controlsDisabled = locked || loading;
  const remove = !!keyRef && !apiKey;
  return (
    <>
      <label className="chapter-ai-field">
        <span>{tr("模型服务")}</span>
        <select data-ai="service" value={service} disabled={locked}
          onChange={(event) => update(readAiChoice(event.target.value as AiService))}>
          <option value="deepseek">DeepSeek</option>
          <option value="openai">OpenAI</option>
          <option value="anthropic">Anthropic</option>
          <option value="custom">{tr("自定义服务")}</option>
        </select>
      </label>
      {service === "custom" && (
        <label className="chapter-ai-field chapter-ai-wide">
          <span>{tr("服务地址")}</span>
          <input data-ai="url" type="url" autoComplete="off" spellCheck={false} value={baseUrl} disabled={locked}
            placeholder="https://example.com/v1"
            onChange={(event) => update(readAiChoice("custom", protocol, event.target.value))} />
        </label>
      )}
      <label className="chapter-ai-field">
        <span>{tr("接口协议")}</span>
        <select data-ai="protocol" value={protocol} disabled={locked || serviceProtocols[service].length === 1}
          onChange={(event) => {
            const selected = event.target.value as ChapterAiProtocol;
            const next = readAiChoice(service, selected);
            update(service === "custom" && !next.provider.baseUrl ? readAiChoice(service, selected, baseUrl) : next);
          }}>
          {serviceProtocols[service].map((id) => <option key={id} value={id}>{aiProtocols[id]}</option>)}
        </select>
      </label>
      <div className="chapter-ai-field">
        <span>{tr("API 密钥")}</span>
        <div className="chapter-ai-credential">
          <input data-ai="key" type="password" autoComplete="off" autoCapitalize="none" spellCheck={false}
            aria-label={tr("API 密钥")} disabled={locked} value={apiKey ?? ""} maxLength={4096}
            title={keyRef ? tr("已保存，可输入新密钥") : undefined}
            placeholder={keyRef ? tr("密钥已保存") : target?.local ? tr("本机服务可留空") : tr("输入密钥")}
            onChange={(event) => update({
              ...choice, provider: { ...provider, apiKey: event.target.value.trim() || null },
              models: [], manual: true,
            })} />
          {(apiKey || keyRef || !target?.local) && (
            <button type="button" className="btn small ghost" data-chapter-action="ai-key"
              disabled={controlsDisabled || !target || (!apiKey && !keyRef)}
              title={web
                ? remove ? tr("删除服务器上的加密密钥") : tr("在服务器上加密保存，仅此浏览器可复用。")
                : remove ? tr("从系统凭据库移除密钥") : tr("保存到系统凭据库。不保存则仅本次使用。")}
              onClick={() => { setError(null); onKeyAction(remove); }}>
              {keyBusy ? tr("处理中…") : remove ? tr("移除密钥") : keyRef ? tr("替换密钥") : tr("保存密钥")}
            </button>
          )}
        </div>
      </div>
      <div className="chapter-ai-field chapter-ai-wide">
        <span>{tr("识别模型")}</span>
        {manual ? (
          <input data-ai="model" aria-label={tr("识别模型")} value={model} disabled={controlsDisabled}
            maxLength={200} autoComplete="off" autoCapitalize="none" spellCheck={false}
            placeholder={tr("输入支持图片的模型 ID")}
            onChange={(event) => update({ ...choice, model: event.target.value })} />
        ) : (
          <select data-ai="models" aria-label={tr("识别模型")} value={model.trim()} disabled={controlsDisabled}
            onChange={(event) => update({ ...choice, model: event.target.value })}>
            <option value="" disabled>{tr("选择支持图片的模型")}</option>
            {!current && model.trim() && (
              <option value={model.trim()}>{tr("{0} · 手动输入", model.trim())}</option>
            )}
            {models.map(({ id, imageInput }) => (
              <option key={id} value={id} disabled={imageInput === false}>
                {imageInput === false ? tr("{0} · 不支持图片", id) : imageInput ? tr("{0} · 支持图片", id) : id}
              </option>
            ))}
          </select>
        )}
        {models.length > 0 && (
          <button type="button" className="btn small ghost" data-chapter-action="ai-manual" disabled={controlsDisabled}
            onClick={() => update({ ...choice, manual: !manual })}>
            {manual ? tr("从列表选择") : tr("手动输入")}
          </button>
        )}
        <button type="button" className="btn small ghost" data-chapter-action="ai-models"
          disabled={controlsDisabled || !target || (!apiKey && !keyRef && !target.local)} onClick={() => void list()}>
          {loading ? tr("获取中…") : models.length ? tr("刷新模型（{0}）", models.length) : tr("获取模型")}
        </button>
      </div>
      {keyError ? (
        <span className="chapter-ai-wide chapter-ocr-engine-warning" role="alert">
          {describeChapterOcrError(keyError) ?? (web
            ? tr("无法保存或移除密钥，请检查服务器存储权限。")
            : tr("系统凭据库不可用，请先解锁，或临时输入密钥。"))}
        </span>
      ) : error ? (
        <span className="chapter-ai-wide chapter-ocr-engine-warning" role="alert">
          {describeChapterOcrError(error) ?? tr("未能获取模型列表，可手动输入模型 ID。")}
        </span>
      ) : baseUrl && !target ? (
        <span className="chapter-ai-wide chapter-ocr-engine-warning" role="note">
          {tr("请填写 HTTPS 地址。仅本机服务可用 HTTP。")}
        </span>
      ) : current?.imageInput === false ? (
        <span className="chapter-ai-wide chapter-ocr-engine-warning" role="note">
          {tr("这个模型不支持图片，请换一个。")}
        </span>
      ) : web ? (
        <span className="chapter-ai-wide hint-line" role="note">
          {service === "custom"
            ? tr("自定义地址须在服务器上启用。密钥加密保存在服务器，仅此浏览器可复用。")
            : tr("密钥加密保存在服务器，仅此浏览器可复用。")}
        </span>
      ) : null}
    </>
  );
}
