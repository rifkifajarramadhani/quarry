import type { Cell } from "../../src/protocol/generated";
import type { QueryViewState } from "../../src/shared/webview-messages";

export interface PageTarget {
  resultId: string;
  offset: number;
}

export interface Page extends PageTarget {
  rows: Cell[][];
  totalKnown: number;
  complete: boolean;
}

interface ViewState {
  query: QueryViewState | null;
  page: Page | null;
  pageError: string | null;
  offset: number;
}

type Action =
  | { type: "query"; query: QueryViewState | null }
  | { type: "page"; page: Page }
  | { type: "pageError"; target: PageTarget; message: string }
  | { type: "goto"; offset: number };

export const initialViewState: ViewState = {
  query: null,
  page: null,
  pageError: null,
  offset: 0,
};

export function isCurrentPage(
  target: PageTarget,
  resultId: string | null | undefined,
  offset: number,
): boolean {
  return target.resultId === resultId && target.offset === offset;
}

export function reduceView(state: ViewState, action: Action): ViewState {
  switch (action.type) {
    case "query": {
      const resultId = action.query?.resultId;
      if (resultId && resultId === state.query?.resultId) {
        return { ...state, query: action.query };
      }
      return { ...initialViewState, query: action.query };
    }
    case "page":
      return isCurrentPage(action.page, state.query?.resultId, state.offset)
        ? { ...state, page: action.page, pageError: null }
        : state;
    case "pageError":
      return isCurrentPage(action.target, state.query?.resultId, state.offset)
        ? { ...state, pageError: action.message }
        : state;
    case "goto":
      return { ...state, offset: action.offset, pageError: null };
  }
}
