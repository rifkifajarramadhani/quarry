import { StrictMode } from "react";
import { createRoot } from "react-dom/client";
import { OpsWorkspaceApp } from "../surfaces/OpsWorkspaceApp";
import "../ui/theme.css";

const container = document.getElementById("root");
if (container) {
  createRoot(container).render(
    <StrictMode>
      <OpsWorkspaceApp />
    </StrictMode>,
  );
}
