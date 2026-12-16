import { tr } from "./i18n/text.ts";
import { Component, StrictMode } from "react";
import type { ErrorInfo, ReactNode } from "react";
import { createRoot } from "react-dom/client";
import App from "./App";
import { ChapterPreviewWindow } from "./components/ChapterPreviewWindow";

type ErrorBoundaryProps = { children: ReactNode };
type ErrorBoundaryState = { error: Error | null };

/**
 * 顶层错误边界：生产态 WebView2 没有浏览器刷新栏，任一渲染异常都会白屏，
 * 这里给出诊断入口（错误信息 + 重新加载）。样式复用 App.css 的 .crash-screen。
 */
class ErrorBoundary extends Component<ErrorBoundaryProps, ErrorBoundaryState> {
  state: ErrorBoundaryState = { error: null };

  static getDerivedStateFromError(error: Error): ErrorBoundaryState {
    return { error };
  }

  componentDidCatch(error: Error, info: ErrorInfo) {
    console.error("Blushift UI 渲染异常：", error, info.componentStack);
  }

  render() {
    const { error } = this.state;
    if (error !== null) {
      return (
        <div className="crash-screen" role="alert">
          <h1>{tr("界面渲染异常")}</h1>
          <p className="muted">{tr("Blushift 遇到了未处理的界面错误，可先尝试重新加载；若反复出现请附带下方信息反馈。")}</p>
          <pre className="crash-detail">{error.message}</pre>
          <button type="button" className="btn primary" onClick={() => window.location.reload()}>
            {tr("重新加载")}
          </button>
        </div>
      );
    }
    return this.props.children;
  }
}

const rootElement = document.getElementById("root");
if (rootElement === null) {
  document.body.textContent = tr("Blushift 启动失败：找不到 #root 挂载点。");
  throw new Error(tr("Blushift 启动失败：#root 挂载点不存在"));
}

createRoot(rootElement).render(
  <StrictMode>
    <ErrorBoundary>
      {"__BLUSHIFT_CHAPTER_PREVIEW__" in window ? <ChapterPreviewWindow /> : <App />}
    </ErrorBoundary>
  </StrictMode>,
);
