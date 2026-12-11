type Schema = {
	type?: string | string[];
	properties?: Record<string, Schema>;
	required?: string[];
	default?: unknown;
	enum?: unknown[];
	const?: unknown;
	$ref?: string;
	$defs?: Record<string, Schema>;
	oneOf?: Schema[];
	anyOf?: Schema[];
};

/** A starting value for a form: the required shape of a JSON Schema, with empty values to fill in. */
export function skeleton(schema: unknown): unknown {
	const root = (schema ?? {}) as Schema;
	const walk = (node: Schema, depth: number): unknown => {
		if (depth > 5) return null;
		if (node.$ref) {
			const named = root.$defs?.[node.$ref.replace('#/$defs/', '')];
			return named ? walk(named, depth + 1) : null;
		}
		if (node.default !== undefined) return node.default;
		if (node.const !== undefined) return node.const;
		if (node.enum) return node.enum[0];
		const choice = (node.oneOf ?? node.anyOf)?.[0];
		if (choice) return walk(choice, depth + 1);
		const type = Array.isArray(node.type) ? node.type[0] : node.type;
		switch (type) {
			case 'object':
				return Object.fromEntries(
					Object.entries(node.properties ?? {})
						.filter(([name]) => node.required?.includes(name))
						.map(([name, property]) => [name, walk(property, depth + 1)])
				);
			case 'array':
				return [];
			case 'string':
				return '';
			case 'integer':
			case 'number':
				return 0;
			case 'boolean':
				return false;
			default:
				return null;
		}
	};
	return walk(root, 0);
}
