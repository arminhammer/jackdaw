import { describe as suite, expect, it } from 'vitest';
import { blank, describe, skeleton, variantIndex, type Schema } from './schema.ts';

const order: Schema = {
	type: 'object',
	properties: {
		amount: { type: 'integer', minimum: 1 },
		card: { type: 'string' },
		note: { type: ['string', 'null'] }
	},
	required: ['amount', 'card']
};

suite('describe', () => {
	it('reads the properties of an object, and which are required', () => {
		const { field } = describe(order, order);
		expect(field).toMatchObject({ kind: 'object' });
		if (field.kind !== 'object') throw new Error('not an object');
		expect(field.properties.map((p) => [p.name, p.required])).toEqual([
			['amount', true],
			['card', true],
			['note', false]
		]);
	});

	it('knows a type that also allows null, either way it is written', () => {
		expect(describe({}, { type: ['string', 'null'] })).toMatchObject({
			field: { kind: 'string' },
			nullable: true
		});
		expect(describe({}, { anyOf: [{ type: 'integer' }, { type: 'null' }] })).toMatchObject({
			field: { kind: 'number', integer: true },
			nullable: true
		});
	});

	it('follows references into the definitions', () => {
		const root: Schema = {
			$ref: '#/$defs/Card',
			$defs: { Card: { type: 'string', description: 'a card number' } }
		};
		expect(describe(root, root)).toMatchObject({
			field: { kind: 'string' },
			description: 'a card number'
		});
	});

	it('makes an enum of a oneOf of constants, as schemars writes a unit enum', () => {
		const schema = { oneOf: [{ const: 'low' }, { const: 'high' }] };
		expect(describe(schema, schema).field).toEqual({
			kind: 'enum',
			options: ['low', 'high']
		});
	});

	it('makes a choice of the other oneOfs, and names the variants', () => {
		const schema: Schema = {
			oneOf: [
				{
					type: 'object',
					properties: { Card: { type: 'string' } },
					required: ['Card']
				},
				{
					type: 'object',
					properties: { Cash: { type: 'integer' } },
					required: ['Cash']
				}
			]
		};
		const { field } = describe(schema, schema);
		expect(field.kind).toBe('choice');
		if (field.kind !== 'choice') throw new Error('not a choice');
		expect(field.variants.map((v) => v.label)).toEqual(['Card', 'Cash']);
	});

	it('leaves what it cannot lay out to JSON', () => {
		expect(describe({}, {}).field.kind).toBe('json');
		expect(describe({}, { type: 'object' }).field.kind).toBe('json');
		expect(
			describe({}, {
				type: 'array',
				items: [{ type: 'string' }]
			} as unknown as Schema).field.kind
		).toBe('json');
	});
});

suite('blank and skeleton', () => {
	it('fills the required properties with empty values and leaves the optional ones out', () => {
		expect(skeleton(order)).toEqual({ amount: 1, card: '' });
	});

	it('starts an optional property that has a default at the default, and leaves the others out', () => {
		const schema: Schema = {
			type: 'object',
			properties: {
				documents: { type: 'integer' },
				shard_size: { type: 'integer', default: 10 },
				note: { type: 'string' }
			},
			required: ['documents']
		};
		expect(skeleton(schema)).toEqual({ documents: 0, shard_size: 10 });
	});

	it('uses a default when there is one', () => {
		expect(blank({}, { type: 'string', default: 'visa' })).toBe('visa');
	});

	it('starts an array empty, an enum at its first option and a choice at its first variant', () => {
		expect(blank({}, { type: 'array', items: { type: 'string' } })).toEqual([]);
		expect(blank({}, { enum: ['a', 'b'] })).toBe('a');
		expect(blank({}, { oneOf: [{ type: 'string' }, { type: 'integer' }] })).toBe('');
	});

	it('is null for a schema it knows nothing of', () => {
		expect(skeleton(undefined)).toBeNull();
		expect(skeleton({})).toBeNull();
	});
});

suite('variantIndex', () => {
	const root: Schema = {};
	const variants = [
		{
			schema: {
				type: 'object',
				properties: { Card: { type: 'string' } },
				required: ['Card']
			}
		},
		{
			schema: {
				type: 'object',
				properties: { Cash: { type: 'integer' } },
				required: ['Cash']
			}
		}
	] as { schema: Schema }[];

	it('tells which variant a value is', () => {
		expect(variantIndex(root, variants, { Cash: 5 })).toBe(1);
		expect(variantIndex(root, variants, { Card: 'visa' })).toBe(0);
	});

	it('picks the first for what fits none', () => {
		expect(variantIndex(root, variants, 7)).toBe(0);
	});

	it('uses a constant property to tell variants apart', () => {
		const tagged = [
			{
				type: 'object',
				properties: { kind: { const: 'a' } },
				required: ['kind']
			},
			{
				type: 'object',
				properties: { kind: { const: 'b' } },
				required: ['kind']
			}
		].map((schema) => ({ schema })) as { schema: Schema }[];
		expect(variantIndex(root, tagged, { kind: 'b' })).toBe(1);
	});
});
