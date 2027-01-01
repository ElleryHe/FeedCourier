import { AlertTriangle, RefreshCw, RotateCcw } from "lucide-react";
import { Component, type ErrorInfo, type ReactNode } from "react";
import { Button, Card, CardContent } from "@/components/ui/primitives";
import { useI18n } from "@/i18n";

const CHUNK_LOAD_ERROR_PATTERNS = [
  /failed to fetch dynamically imported module/i,
  /error loading dynamically imported module/i,
  /importing a module script failed/i,
  /loading(?: css)? chunk [\w-]+ failed/i,
  /unable to preload css/i,
];

export function isChunkLoadError(error: unknown): boolean {
  if (error instanceof Error) {
    if (error.name === "ChunkLoadError") {
      return true;
    }
    if (
      CHUNK_LOAD_ERROR_PATTERNS.some((pattern) => pattern.test(error.message))
    ) {
      return true;
    }
  } else if (typeof error === "string") {
    if (CHUNK_LOAD_ERROR_PATTERNS.some((pattern) => pattern.test(error))) {
      return true;
    }
  }
  return false;
}

interface ErrorBoundaryCoreProps {
  children: ReactNode;
  scope: "root" | "section";
  title: string;
  description: string;
  chunkErrorTitle: string;
  chunkErrorDesc: string;
  retryLabel: string;
  reloadLabel: string;
  onRetry?: () => void;
}

interface ErrorBoundaryCoreState {
  hasError: boolean;
  errorMessage: string | null;
  isChunkError: boolean;
}

class ErrorBoundaryCore extends Component<
  ErrorBoundaryCoreProps,
  ErrorBoundaryCoreState
> {
  state: ErrorBoundaryCoreState = {
    hasError: false,
    errorMessage: null,
    isChunkError: false,
  };

  static getDerivedStateFromError(error: unknown): ErrorBoundaryCoreState {
    const message =
      error instanceof Error && error.message
        ? error.message
        : typeof error === "string"
          ? error
          : null;
    return {
      hasError: true,
      errorMessage: message,
      isChunkError: isChunkLoadError(error),
    };
  }

  componentDidCatch(error: Error, info: ErrorInfo) {
    console.error("[FeedCourier ErrorBoundary]", error, info.componentStack);
  }

  private handleRetry = () => {
    this.props.onRetry?.();
    this.setState({
      hasError: false,
      errorMessage: null,
      isChunkError: false,
    });
  };

  private handleReload = () => {
    window.location.reload();
  };

  render() {
    if (!this.state.hasError) {
      return this.props.children;
    }

    const title = this.state.isChunkError
      ? this.props.chunkErrorTitle
      : this.props.title;
    const description = this.state.isChunkError
      ? this.props.chunkErrorDesc
      : this.props.description;

    const card = (
      <Card
        role="alert"
        className="w-full max-w-lg border-rose-200 bg-rose-50/50 dark:border-rose-900/60 dark:bg-rose-950/20"
      >
        <CardContent className="space-y-4 pt-6">
          <div className="flex items-start gap-3">
            <AlertTriangle
              className="mt-0.5 h-5 w-5 shrink-0 text-rose-600 dark:text-rose-400"
              aria-hidden="true"
            />
            <div className="min-w-0 space-y-1">
              <h2 className="text-sm font-semibold text-zinc-900 dark:text-zinc-100">
                {title}
              </h2>
              <p className="text-xs leading-relaxed text-zinc-600 dark:text-zinc-400">
                {description}
              </p>
              {this.state.errorMessage && (
                <p className="mt-2 rounded-md border border-rose-200/80 bg-white/80 px-2.5 py-1.5 font-mono text-[11px] break-all text-rose-700 dark:border-rose-900/60 dark:bg-zinc-950/70 dark:text-rose-300">
                  {this.state.errorMessage}
                </p>
              )}
            </div>
          </div>
          <div className="flex flex-wrap items-center justify-end gap-2">
            {this.state.isChunkError ? (
              <>
                <Button variant="outline" size="sm" onClick={this.handleRetry}>
                  <RefreshCw className="h-3.5 w-3.5" aria-hidden="true" />
                  {this.props.retryLabel}
                </Button>
                <Button size="sm" onClick={this.handleReload}>
                  <RotateCcw className="h-3.5 w-3.5" aria-hidden="true" />
                  {this.props.reloadLabel}
                </Button>
              </>
            ) : (
              <>
                <Button variant="outline" size="sm" onClick={this.handleReload}>
                  <RotateCcw className="h-3.5 w-3.5" aria-hidden="true" />
                  {this.props.reloadLabel}
                </Button>
                <Button size="sm" onClick={this.handleRetry}>
                  <RefreshCw className="h-3.5 w-3.5" aria-hidden="true" />
                  {this.props.retryLabel}
                </Button>
              </>
            )}
          </div>
        </CardContent>
      </Card>
    );

    if (this.props.scope === "root") {
      return (
        <div className="flex min-h-screen items-center justify-center bg-zinc-50 p-6 text-zinc-900 dark:bg-zinc-950 dark:text-zinc-100">
          {card}
        </div>
      );
    }

    return <div className="flex justify-center py-8">{card}</div>;
  }
}

export interface ErrorBoundaryProps {
  children: ReactNode;
  scope?: "root" | "section";
  onRetry?: () => void;
}

export function ErrorBoundary({
  children,
  scope = "section",
  onRetry,
}: ErrorBoundaryProps) {
  const { m } = useI18n();
  return (
    <ErrorBoundaryCore
      scope={scope}
      title={m.common.errorBoundaryTitle}
      description={m.common.errorBoundaryDesc}
      chunkErrorTitle={m.common.chunkErrorTitle}
      chunkErrorDesc={m.common.chunkErrorDesc}
      retryLabel={m.common.retry}
      reloadLabel={m.common.reloadPage}
      onRetry={onRetry}
    >
      {children}
    </ErrorBoundaryCore>
  );
}
