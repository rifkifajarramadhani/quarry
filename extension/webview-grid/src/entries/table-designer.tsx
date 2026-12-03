import { StrictMode } from "react";
import { createRoot } from "react-dom/client";
import { TableDesignerApp } from "../surfaces/TableDesignerApp";
import "../ui/theme.css";

const container = document.getElementById("root");
if (container) {
  createRoot(container).render(
    <StrictMode>
      <TableDesignerApp />
    </StrictMode>,
  );
}
