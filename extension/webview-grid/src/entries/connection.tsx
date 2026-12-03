import { StrictMode } from "react";
import { createRoot } from "react-dom/client";
import { ConnectionEditorApp } from "../surfaces/ConnectionEditorApp";
import "../ui/theme.css";

const container = document.getElementById("root");
if (container) {
  createRoot(container).render(
    <StrictMode>
      <ConnectionEditorApp />
    </StrictMode>,
  );
}
