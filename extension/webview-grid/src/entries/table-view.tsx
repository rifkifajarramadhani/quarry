import { StrictMode } from "react";
import { createRoot } from "react-dom/client";
import "@glideapps/glide-data-grid/dist/index.css";
import "../ui/theme.css";

function TableViewShell() {
  return (
    <div className="q-surface">
      <div className="q-body">Table Data View</div>
    </div>
  );
}

const container = document.getElementById("root");
if (container) {
  createRoot(container).render(
    <StrictMode>
      <TableViewShell />
    </StrictMode>,
  );
}
