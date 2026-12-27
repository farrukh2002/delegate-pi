import { describe, expect, it } from "vitest";
import { getPiUserAgent } from "../src/utils/pi-user-agent.ts";

describe("getPiUserAgent", () => {
	it("formats the user agent expected by pi.dev", () => {
		expect(getPiUserAgent("1.2.3")).toBe("pi/1.2.3");
	});
});
