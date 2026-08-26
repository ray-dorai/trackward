/**
 * OMP adapter. OMP retains pi's extension lifecycle, so Trackward uses the
 * same audited implementation while selecting an OMP-specific identity via
 * TRACKWARD_AGENT_NAME (set by the install wrapper or environment).
 */
export default async function registerOmpTrackward(omp: unknown) {
	process.env.TRACKWARD_AGENT_NAME ??= "omp";
	const { default: register } = await import("../pi/trackward-pi.ts");
	register(omp as never);
}
