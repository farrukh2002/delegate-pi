import { formatUserAgent } from "@earendil-works/pi-ai";

/** pi's `User-Agent` for its own requests to pi.dev. */
export function getPiUserAgent(version: string): string {
	return formatUserAgent({ userAgent: "detailed", version });
}
