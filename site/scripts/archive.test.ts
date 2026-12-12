import { expect, test } from 'bun:test';
import worker from '../worker/index';

test('archive pages reach the asset binding while retired course links still redirect', async () => {
	const env = {
		ASSETS: {
			async fetch(request: Request) {
				const file = Bun.file(new URL(`../dist${new URL(request.url).pathname}.html`, import.meta.url));
				return new Response(await file.text(), { headers: { 'content-type': 'text/html' } });
			},
		},
	} as unknown as Parameters<typeof worker.fetch>[1];
	const get = (path: string) => worker.fetch(new Request(`http://localhost/blaze${path}`), env);
	for (const [path, link] of [
		['/updates', '/updates/const-macros'],
		['/updates/const-macros', '/updates/const-macro-trees'],
		['/updates/const-macro-trees', '/updates/const-macros'],
	]) {
		const response = await get(path);
		expect(response.status).toBe(200);
		expect(await response.text()).toContain(`href="/blaze${link}"`);
	}
	for (const path of ['/learn', '/updates/why-rebuilt']) {
		const retired = await get(`${path}?from=history`);
		expect(retired.status).toBe(301);
		expect(retired.headers.get('location')).toBe('/blaze/?from=history');
	}
});
