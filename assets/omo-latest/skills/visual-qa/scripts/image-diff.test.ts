import { expect, test } from "bun:test"
import { diffImages } from "./image-diff"
import type { DecodedImage } from "./types"

function image(width: number, height: number, changed?: { x: number; y: number }): DecodedImage {
	const rgba = new Uint8Array(width * height * 4).fill(255)
	if (changed) rgba[(changed.y * width + changed.x) * 4] = 0
	return { width, height, rgba, hasTransparentPixels: false }
}

test("a hotspot contains the pixel that differs when the size is not a multiple of the grid", () => {
	const width = 100
	const height = 13
	for (let y = 0; y < height; y++) {
		for (let x = 0; x < width; x++) {
			const { hotspots } = diffImages(image(width, height), image(width, height, { x, y }))
			expect(hotspots).toHaveLength(1)
			const [spot] = hotspots
			const inside = spot && x >= spot.x && x < spot.x + spot.width && y >= spot.y && y < spot.y + spot.height
			expect({ x, y, inside }).toEqual({ x, y, inside: true })
		}
	}
})
