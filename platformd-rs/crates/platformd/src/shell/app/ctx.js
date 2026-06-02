// Shared app context: navigation + cross-cutting actions provided by the
// top-level App (main.js) and consumed by the tab components. Kept in its
// own module so tabs can import it without a cycle back through main.js.
import { createContext, useContext } from "@app/preact.js";

export const AppCtx = createContext(null);
export const useApp = () => useContext(AppCtx);
