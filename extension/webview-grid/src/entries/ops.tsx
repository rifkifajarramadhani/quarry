import { StrictMode } from "react";
import { createRoot } from "react-dom/client";
import "../ui/theme.css";

function OpsShell() {
  return (
    <div className="q-surface">
      <div className="q-body">Workspace Operations</div>
    </div>
  );
}

const container = document.getElementById("root");
if (container) {
  createRoot(container).render(
    <StrictMode>
      <OpsShell />
    </StrictMode>,
  );
}
