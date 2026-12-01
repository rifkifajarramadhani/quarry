import { describe, expect, it } from "vitest";
import { CoreError, toCoreError } from "../../src/core/core-error";

describe("toCoreError", () => {
  it("reads the stable code from JSON-RPC error data", () => {
    const err = toCoreError({
      code: -32000,
      message: 'near "SELEC": syntax error',
      data: { code: "SQL_ERROR", sqlstate: "42601", position: 1 },
    });
    expect(err).toBeInstanceOf(CoreError);
    expect(err.code).toBe("SQL_ERROR");
    expect(err.position).toBe(1);
    expect(err.sqlstate).toBe("42601");
    expect(err.message).toBe('near "SELEC": syntax error');
  });

  it("maps unknown codes to INTERNAL and transport failures to CORE_UNAVAILABLE", () => {
    expect(toCoreError({ message: "x", data: { code: "FUTURE_CODE" } }).code).toBe("INTERNAL");
    expect(toCoreError(new Error("Connection is closed")).code).toBe("CORE_UNAVAILABLE");
    expect(toCoreError("boom").code).toBe("CORE_UNAVAILABLE");
  });

  it("passes CoreError through", () => {
    const original = new CoreError("gone", "SESSION_LOST");
    expect(toCoreError(original)).toBe(original);
  });
});
