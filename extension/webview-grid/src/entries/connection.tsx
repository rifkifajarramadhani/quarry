import { StrictMode } from "react";
import { createRoot } from "react-dom/client";
import "../ui/theme.css";

function ConnectionShell() {
  return (
    <div className="q-surface">
      <div className="q-body">Connection Editor</div>
    </div>
  );
}

const container = document.getElementById("root");
if (container) {
  createRoot(container).render(
    <StrictMode>
      <ConnectionShell />
    </StrictMode>,
  );
}
