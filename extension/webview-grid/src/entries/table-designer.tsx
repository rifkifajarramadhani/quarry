import { StrictMode } from "react";
import { createRoot } from "react-dom/client";
import "../ui/theme.css";

function TableDesignerShell() {
  return (
    <div className="q-surface">
      <div className="q-body">Table Designer</div>
    </div>
  );
}

const container = document.getElementById("root");
if (container) {
  createRoot(container).render(
    <StrictMode>
      <TableDesignerShell />
    </StrictMode>,
  );
}
