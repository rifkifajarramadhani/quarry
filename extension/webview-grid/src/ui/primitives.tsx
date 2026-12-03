import type {
  ButtonHTMLAttributes,
  InputHTMLAttributes,
  ReactNode,
  SelectHTMLAttributes,
} from "react";

export type ButtonVariant = "primary" | "secondary" | "danger" | "ghost";

export interface ButtonProps extends ButtonHTMLAttributes<HTMLButtonElement> {
  variant?: ButtonVariant;
  size?: "md" | "sm";
}

export function Button({
  variant = "secondary",
  size = "md",
  className = "",
  type = "button",
  ...rest
}: ButtonProps) {
  const variantClass = variant === "secondary" ? "" : `q-btn-${variant}`;
  const sizeClass = size === "sm" ? "q-btn-sm" : "";
  return (
    <button
      type={type}
      className={`q-btn ${variantClass} ${sizeClass} ${className}`.trim()}
      {...rest}
    />
  );
}

export interface FieldProps {
  label: string;
  htmlFor?: string | undefined;
  hint?: string | undefined;
  error?: string | undefined;
  children: ReactNode;
}

export function Field({ label, htmlFor, hint, error, children }: FieldProps) {
  return (
    <div className="q-field">
      <label className="q-label" htmlFor={htmlFor}>
        {label}
      </label>
      {children}
      {error ? <span className="q-field-error">{error}</span> : null}
      {!error && hint ? <span className="q-hint">{hint}</span> : null}
    </div>
  );
}

export function TextInput({ className = "", ...rest }: InputHTMLAttributes<HTMLInputElement>) {
  return <input className={`q-input ${className}`.trim()} {...rest} />;
}

export function SelectInput({ className = "", ...rest }: SelectHTMLAttributes<HTMLSelectElement>) {
  return <select className={`q-select ${className}`.trim()} {...rest} />;
}

export interface CheckboxProps {
  id?: string;
  checked: boolean;
  onChange: (checked: boolean) => void;
  label: string;
  disabled?: boolean;
}

export function Checkbox({ id, checked, onChange, label, disabled }: CheckboxProps) {
  return (
    <label className="q-checkbox" htmlFor={id}>
      <input
        id={id}
        type="checkbox"
        checked={checked}
        disabled={disabled}
        onChange={(event) => onChange(event.target.checked)}
      />
      <span>{label}</span>
    </label>
  );
}

export interface TabItem<T extends string> {
  id: T;
  label: string;
  badge?: string | number | undefined;
}

export function Tabs<T extends string>({
  items,
  active,
  onSelect,
  ariaLabel,
}: {
  items: readonly TabItem<T>[];
  active: T;
  onSelect: (id: T) => void;
  ariaLabel: string;
}) {
  return (
    <div className="q-tabs" role="tablist" aria-label={ariaLabel}>
      {items.map((item) => (
        <button
          key={item.id}
          type="button"
          role="tab"
          className="q-tab"
          aria-selected={active === item.id}
          onClick={() => onSelect(item.id)}
        >
          {item.label}
          {item.badge !== undefined ? <span className="q-badge"> {item.badge}</span> : null}
        </button>
      ))}
    </div>
  );
}

export function Banner({
  tone = "info",
  title,
  children,
}: {
  tone?: "info" | "success" | "warning" | "error";
  title?: string;
  children: ReactNode;
}) {
  const role = tone === "error" || tone === "warning" ? "alert" : "status";
  return (
    <div className={`q-banner q-banner-${tone}`} role={role}>
      {title ? <strong>{title}</strong> : null}
      <div>{children}</div>
    </div>
  );
}

export function Badge({
  tone,
  children,
}: {
  tone?: "dev" | "staging" | "production";
  children: ReactNode;
}) {
  const toneClass = tone ? `q-badge-${tone}` : "";
  return <span className={`q-badge ${toneClass}`.trim()}>{children}</span>;
}

export function Section({
  title,
  actions,
  children,
}: {
  title?: string;
  actions?: ReactNode;
  children: ReactNode;
}) {
  return (
    <section className="q-section">
      {title || actions ? (
        <div className="q-row" style={{ justifyContent: "space-between" }}>
          {title ? <h3 className="q-section-title">{title}</h3> : <span />}
          {actions}
        </div>
      ) : null}
      {children}
    </section>
  );
}

export function Modal({
  title,
  onClose,
  footer,
  children,
}: {
  title: string;
  onClose: () => void;
  footer?: ReactNode;
  children: ReactNode;
}) {
  return (
    <div className="q-modal-backdrop" role="dialog" aria-modal="true" aria-label={title}>
      <div className="q-modal">
        <div className="q-modal-header">
          <h2 className="q-modal-title">{title}</h2>
          <Button variant="ghost" size="sm" onClick={onClose} aria-label="Close">
            ×
          </Button>
        </div>
        <div className="q-modal-body">{children}</div>
        {footer ? <div className="q-modal-footer">{footer}</div> : null}
      </div>
    </div>
  );
}

export function SqlPreviewBlock({ sql }: { sql: string }) {
  return <pre className="q-code">{sql}</pre>;
}
