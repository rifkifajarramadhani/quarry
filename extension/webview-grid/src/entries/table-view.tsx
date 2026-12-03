import { StrictMode } from "react";
import { createRoot } from "react-dom/client";
import "@glideapps/glide-data-grid/dist/index.css";
import "../ui/theme.css";
import { TableDataViewApp } from "../surfaces/TableDataViewApp";

const container = document.getElementById("root");
if (container) {
  createRoot(container).render(
    <StrictMode>
      <TableDataViewApp />
    </StrictMode>,
  );
}
