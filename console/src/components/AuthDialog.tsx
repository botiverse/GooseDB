import { useEffect, useRef, useState } from "react";
import { api, ApiError, isValidBearerAscii, setBearerToken } from "../api";

interface AuthDialogProps {
  open: boolean;
  onUnlocked: () => void;
}

export function AuthDialog({ open, onUnlocked }: AuthDialogProps) {
  const dialogRef = useRef<HTMLDialogElement | null>(null);
  const inputRef = useRef<HTMLInputElement | null>(null);
  const [token, setToken] = useState("");
  const [error, setError] = useState<string | null>(null);
  const [busy, setBusy] = useState(false);

  useEffect(() => {
    const el = dialogRef.current;
    if (!el) return;
    if (open && !el.open) {
      el.showModal();
      setTimeout(() => inputRef.current?.focus(), 0);
    } else if (!open && el.open) {
      el.close();
    }
  }, [open]);

  async function handleSubmit(e: React.FormEvent) {
    e.preventDefault();
    const trimmed = token.trim();
    if (!trimmed || !isValidBearerAscii(trimmed)) {
      setError("Token must contain printable ASCII characters only.");
      return;
    }
    setBusy(true);
    setError(null);
    try {
      await api.verifyToken(trimmed);
      setBearerToken(trimmed);
      setToken("");
      onUnlocked();
    } catch (err) {
      if (err instanceof ApiError && err.status === 401) {
        setError("Token rejected by coordinator (HTTP 401).");
      } else {
        setError(err instanceof Error ? err.message : "Authentication failed.");
      }
    } finally {
      setBusy(false);
    }
  }

  return (
    <dialog
      id="auth-dialog"
      ref={dialogRef}
      onCancel={(e) => {
        e.preventDefault();
      }}
    >
      <form id="auth-form" onSubmit={handleSubmit} className="flex flex-col gap-4 p-5">
        <div className="flex items-center gap-3">
          <div className="nb-mark">B</div>
          <div>
            <div className="text-[14px] font-bold">Unlock Brisk Console</div>
            <div className="text-[12px]" style={{ color: "var(--ink-3)" }}>
              Bearer token is stored in sessionStorage for this browser tab only.
            </div>
          </div>
        </div>
        <div className="flex flex-col gap-1.5">
          <label htmlFor="auth-token" className="mono text-[11px] font-bold uppercase" style={{ color: "var(--ink-3)" }}>
            Bearer Token
          </label>
          <input
            ref={inputRef}
            id="auth-token"
            type="password"
            className="nb-input mono"
            placeholder="Paste coordinator bearer token..."
            value={token}
            onChange={(e) => setToken(e.target.value)}
            autoComplete="off"
          />
          {error && (
            <div className="rounded px-2.5 py-1.5 text-[12px]" style={{ background: "var(--err-soft)", color: "var(--err-text)" }}>
              {error}
            </div>
          )}
        </div>
        <div className="flex justify-end">
          <button type="submit" className="nb-btn nb-btn-ink" disabled={busy}>
            {busy ? "Verifying..." : "Unlock Console"}
          </button>
        </div>
      </form>
    </dialog>
  );
}
