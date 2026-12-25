/** The part of JSON Schema that the input forms understand. Anything else is edited as JSON. */
export type Schema = {
	type?: string | string[];
	title?: string;
	description?: string;
	properties?: Record<string, Schema>;
	required?: string[];
	items?: Schema;
	default?: unknown;
	enum?: unknown[];
	const?: unknown;
	format?: string;
	minimum?: number;
	maximum?: number;
	minLength?: number;
	maxLength?: number;
	pattern?: string;
	$ref?: string;
	$defs?: Record<string, Schema>;
	definitions?: Record<string, Schema>;
	oneOf?: Schema[];
	anyOf?: Schema[];
	allOf?: Schema[];
};

/** How a value is edited. */
export type Field =
	| {
			kind: 'string';
			format?: string;
			minLength?: number;
			maxLength?: number;
			pattern?: string;
	  }
	| { kind: 'number'; integer: boolean; minimum?: number; maximum?: number }
	| { kind: 'boolean' }
	| { kind: 'enum'; options: unknown[] }
	| {
			kind: 'object';
			properties: { name: string; schema: Schema; required: boolean }[];
	  }
	| { kind: 'array'; items: Schema }
	| { kind: 'choice'; variants: { label: string; schema: Schema }[] }
	| { kind: 'json' };

export interface Described {
	field: Field;
	/** `null` is a value too. */
	nullable: boolean;
	title?: string;
	description?: string;
}

const MAX_DEPTH = 8;

/** Follows `$ref` and a lone `allOf`, keeping the title and description of the referring schema. */
function deref(root: Schema, node: Schema, depth = 0): Schema {
	if (depth > MAX_DEPTH) return {};
	let target: Schema | undefined;
	if (node.$ref) {
		const name = node.$ref.replace(/^#\/(\$defs|definitions)\//, '');
		target = root.$defs?.[name] ?? root.definitions?.[name];
	} else if (node.allOf?.length === 1) {
		target = node.allOf[0];
	}
	if (!target) return node;
	const { $ref: _ref, allOf: _all, ...rest } = node;
	return { ...deref(root, target, depth + 1), ...rest };
}

const isNull = (root: Schema, node: Schema) => {
	const n = deref(root, node);
	return n.type === 'null' || n.const === null;
};

/** What a variant of a `oneOf` is called: its title, the name of the property that tells it apart, or its place. */
function variantLabel(root: Schema, node: Schema, index: number): string {
	const n = deref(root, node);
	if (n.title) return n.title;
	const properties = Object.entries(n.properties ?? {});
	const tag = properties.find(([, p]) => deref(root, p).const !== undefined);
	if (tag) return String(deref(root, tag[1]).const);
	if (n.required?.length === 1) return n.required[0];
	if (n.const !== undefined) return String(n.const);
	return n.type && typeof n.type === 'string' ? `${n.type} ${index + 1}` : `Option ${index + 1}`;
}

/** Says how the value that `node` describes is edited. */
export function describe(root: Schema, node: Schema, depth = 0): Described {
	const n = deref(root, node);
	const meta = { title: n.title, description: n.description };
	if (depth > MAX_DEPTH) return { field: { kind: 'json' }, nullable: false, ...meta };

	let nullable = false;
	let type = n.type;
	if (Array.isArray(type)) {
		const rest = type.filter((t) => t !== 'null');
		nullable = rest.length < type.length;
		type = rest.length === 1 ? rest[0] : undefined;
	}

	const variants = n.oneOf ?? n.anyOf;
	if (variants) {
		const others = variants.filter((v) => !isNull(root, v));
		nullable = nullable || others.length < variants.length;
		if (others.length === 0) return { field: { kind: 'json' }, nullable, ...meta };
		if (others.length === 1) {
			const inner = describe(root, others[0], depth + 1);
			return {
				...inner,
				nullable: nullable || inner.nullable,
				title: meta.title ?? inner.title,
				description: meta.description ?? inner.description
			};
		}
		const consts = others.map((v) => deref(root, v).const);
		if (consts.every((c) => c !== undefined)) {
			return { field: { kind: 'enum', options: consts }, nullable, ...meta };
		}
		return {
			field: {
				kind: 'choice',
				variants: others.map((schema, i) => ({
					label: variantLabel(root, schema, i),
					schema
				}))
			},
			nullable,
			...meta
		};
	}
	if (n.enum) return { field: { kind: 'enum', options: n.enum }, nullable, ...meta };
	if (n.const !== undefined)
		return { field: { kind: 'enum', options: [n.const] }, nullable, ...meta };

	switch (type) {
		case 'string':
			return {
				field: {
					kind: 'string',
					format: n.format,
					minLength: n.minLength,
					maxLength: n.maxLength,
					pattern: n.pattern
				},
				nullable,
				...meta
			};
		case 'integer':
		case 'number':
			return {
				field: {
					kind: 'number',
					integer: type === 'integer',
					minimum: n.minimum,
					maximum: n.maximum
				},
				nullable,
				...meta
			};
		case 'boolean':
			return { field: { kind: 'boolean' }, nullable, ...meta };
		case 'object':
			// An object without named properties is a map, which JSON edits well.
			if (!n.properties) return { field: { kind: 'json' }, nullable, ...meta };
			return {
				field: {
					kind: 'object',
					properties: Object.entries(n.properties).map(([name, schema]) => ({
						name,
						schema,
						required: n.required?.includes(name) ?? false
					}))
				},
				nullable,
				...meta
			};
		case 'array':
			if (!n.items || Array.isArray(n.items)) return { field: { kind: 'json' }, nullable, ...meta };
			return { field: { kind: 'array', items: n.items }, nullable, ...meta };
		default:
			return { field: { kind: 'json' }, nullable, ...meta };
	}
}

/** A starting value for `node`: the default if there is one, else the required shape with empty values to fill in. */
export function blank(root: Schema, node: Schema, depth = 0): unknown {
	if (depth > MAX_DEPTH) return null;
	const n = deref(root, node);
	if (n.default !== undefined) return n.default;
	const { field } = describe(root, n);
	switch (field.kind) {
		case 'string':
			return '';
		case 'number':
			return field.minimum !== undefined && field.minimum > 0 ? field.minimum : 0;
		case 'boolean':
			return false;
		case 'enum':
			return field.options[0];
		case 'object':
			return Object.fromEntries(
				field.properties
					// An optional property that has a default starts as that default.
					.filter((p) => p.required || deref(root, p.schema).default !== undefined)
					.map((p) => [p.name, blank(root, p.schema, depth + 1)])
			);
		case 'array':
			return [];
		case 'choice':
			return blank(root, field.variants[0].schema, depth + 1);
		default:
			return null;
	}
}

/** A starting value for a form: the required shape of a JSON Schema, with empty values to fill in. */
export function skeleton(schema: unknown): unknown {
	const root = (schema ?? {}) as Schema;
	return blank(root, root);
}

/** Which variant of a choice a value looks like, for showing an existing value. Falls back to the first. */
export function variantIndex(root: Schema, variants: { schema: Schema }[], value: unknown): number {
	const kind = value === null ? 'null' : Array.isArray(value) ? 'array' : typeof value;
	const found = variants.findIndex(({ schema }) => {
		const n = deref(root, schema);
		const { field } = describe(root, n);
		switch (field.kind) {
			case 'string':
				return kind === 'string';
			case 'number':
				return kind === 'number';
			case 'boolean':
				return kind === 'boolean';
			case 'array':
				return kind === 'array';
			case 'enum':
				return field.options.includes(value);
			case 'object': {
				if (kind !== 'object') return false;
				const object = value as Record<string, unknown>;
				const required = field.properties.filter((p) => p.required).map((p) => p.name);
				const tags = field.properties.filter((p) => deref(root, p.schema).const !== undefined);
				return (
					required.every((name) => name in object) &&
					tags.every((p) => object[p.name] === deref(root, p.schema).const)
				);
			}
			default:
				return false;
		}
	});
	return found < 0 ? 0 : found;
}
