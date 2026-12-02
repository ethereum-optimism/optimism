package forge

import (
	"fmt"
	"math/big"
	"reflect"

	"github.com/ethereum/go-ethereum/accounts/abi"
	"github.com/ethereum/go-ethereum/common"
)

var (
	commonAddressType = reflect.TypeFor[common.Address]()
	commonHashType    = reflect.TypeFor[common.Hash]()
	bigIntType        = reflect.TypeFor[big.Int]()
)

func GoStructToABITuple(structType reflect.Type, tupleName string) (abi.Type, error) {
	components, err := goStructToABIComponents(structType)
	if err != nil {
		return abi.Type{}, err
	}
	return abi.NewType("tuple", tupleName, components)
}

func goStructToABIComponents(structType reflect.Type) ([]abi.ArgumentMarshaling, error) {
	components := make([]abi.ArgumentMarshaling, 0, structType.NumField())

	for i := 0; i < structType.NumField(); i++ {
		field := structType.Field(i)

		// Use ABI tag if present, otherwise use field name
		fieldName := field.Name
		if abiTag := field.Tag.Get("abi"); abiTag != "" {
			fieldName = abiTag
		}

		component, err := goTypeToABIComponent(field.Type, fieldName)
		if err != nil {
			return nil, fmt.Errorf("unsupported field type %s: %w", field.Type, err)
		}
		components = append(components, component)
	}

	return components, nil
}

func goTypeToABIComponent(goType reflect.Type, name string) (abi.ArgumentMarshaling, error) {
	for goType.Kind() == reflect.Pointer {
		goType = goType.Elem()
	}

	// Handle named primitive ABI types before the generic struct case below.
	switch goType {
	case commonAddressType, commonHashType, bigIntType:
		abiType, err := GoTypeToABIType(goType)
		if err != nil {
			return abi.ArgumentMarshaling{}, err
		}
		return abi.ArgumentMarshaling{Name: name, Type: abiType}, nil
	}

	if goType.Kind() == reflect.Struct {
		components, err := goStructToABIComponents(goType)
		if err != nil {
			return abi.ArgumentMarshaling{}, err
		}
		return abi.ArgumentMarshaling{
			Name:       name,
			Type:       "tuple",
			Components: components,
		}, nil
	}

	abiType, err := GoTypeToABIType(goType)
	if err != nil {
		return abi.ArgumentMarshaling{}, err
	}
	return abi.ArgumentMarshaling{Name: name, Type: abiType}, nil
}

func GoTypeToABIType(goType reflect.Type) (string, error) {
	// handle pointers by dereferencing
	if goType.Kind() == reflect.Pointer {
		goType = goType.Elem()
	}

	// non-standard go types (need to catch these first)
	switch goType {
	case commonAddressType:
		return "address", nil
	case commonHashType:
		return "bytes32", nil
	case bigIntType:
		return "uint256", nil
	}

	// standard go types
	switch goType.Kind() {
	case reflect.Slice:
		elemType := goType.Elem()

		// special case: []byte -> "bytes"
		if elemType.Kind() == reflect.Uint8 {
			return "bytes", nil
		}

		// recursive: []T -> "T[]"
		elemABI, err := GoTypeToABIType(elemType)
		if err != nil {
			return "", fmt.Errorf("unsupported slice element type: %w", err)
		}
		return elemABI + "[]", nil

	case reflect.Array:
		elemType := goType.Elem()
		arrayLen := goType.Len()

		// recursive: [N]T -> "T[N]"
		elemABI, err := GoTypeToABIType(elemType)
		if err != nil {
			return "", fmt.Errorf("unsupported array element type: %w", err)
		}
		return fmt.Sprintf("%s[%d]", elemABI, arrayLen), nil

	case reflect.String:
		return "string", nil
	case reflect.Bool:
		return "bool", nil
	case reflect.Uint8:
		return "uint8", nil
	case reflect.Uint16:
		return "uint16", nil
	case reflect.Uint32:
		return "uint32", nil
	case reflect.Uint64, reflect.Uint:
		return "uint64", nil
	case reflect.Int8:
		return "int8", nil
	case reflect.Int16:
		return "int16", nil
	case reflect.Int32:
		return "int32", nil
	case reflect.Int64, reflect.Int:
		return "int64", nil
	}

	return "", fmt.Errorf("unable to convert go type to abi type: %s", goType)
}

func validateStructFieldCounts(sourceType, targetType reflect.Type) error {
	for sourceType != nil && sourceType.Kind() == reflect.Pointer {
		sourceType = sourceType.Elem()
	}
	for targetType != nil && targetType.Kind() == reflect.Pointer {
		targetType = targetType.Elem()
	}

	if sourceType == nil || targetType == nil || sourceType.Kind() != reflect.Struct || targetType.Kind() != reflect.Struct {
		return nil
	}
	if sourceType.NumField() != targetType.NumField() {
		return fmt.Errorf("struct field count mismatch: source has %d fields, target has %d fields", sourceType.NumField(), targetType.NumField())
	}

	for i := 0; i < sourceType.NumField(); i++ {
		if err := validateStructFieldCounts(sourceType.Field(i).Type, targetType.Field(i).Type); err != nil {
			return fmt.Errorf("field %s: %w", targetType.Field(i).Name, err)
		}
	}
	return nil
}

// ConvertAnonStructToTyped converts anonStruct to T and returns conversion failures as errors.
// The source and target must be structs with equal field counts at every corresponding struct.
func ConvertAnonStructToTyped[T any](anonStruct any) (result T, err error) {
	defer func() {
		if r := recover(); r != nil {
			err = fmt.Errorf("cannot convert anonymous struct to %T: %v", result, r)
		}
	}()
	sourceType := reflect.TypeOf(anonStruct)
	targetType := reflect.TypeFor[T]()
	if sourceType == nil || sourceType.Kind() != reflect.Struct || targetType.Kind() != reflect.Struct {
		return result, fmt.Errorf("both source and target must be structs")
	}
	if err := validateStructFieldCounts(sourceType, targetType); err != nil {
		return result, fmt.Errorf("cannot convert anonymous struct to %T: %w", result, err)
	}
	result = *abi.ConvertType(anonStruct, new(T)).(*T)
	return result, nil
}

type BytesScriptEncoder[T any] struct {
	TypeName string // e.g., "DeploySuperchainInput"
}

func (e *BytesScriptEncoder[T]) Encode(input T) ([]byte, error) {
	inputType, err := GoStructToABITuple(reflect.TypeFor[T](), e.TypeName)
	if err != nil {
		return nil, fmt.Errorf("failed to create input type: %w", err)
	}

	args := abi.Arguments{{Type: inputType}}
	return args.Pack(input)
}

// None is the empty input or output of a script.
type None struct{}

// NoneEncoder encodes None as no input.
type NoneEncoder struct{}

func (NoneEncoder) Encode(None) ([]byte, error) {
	return nil, nil
}

// NoneDecoder decodes an empty return value.
type NoneDecoder struct{}

func (NoneDecoder) Decode(rawOutput []byte) (None, error) {
	if len(rawOutput) != 0 {
		return None{}, fmt.Errorf("expected no script output, got %d bytes", len(rawOutput))
	}
	return None{}, nil
}

var bytesArguments = abi.Arguments{{Type: abi.Type{T: abi.BytesTy}}}

// unpackBytes decodes the return data of a function that returns bytes.
func unpackBytes(returned []byte) ([]byte, error) {
	values, err := bytesArguments.Unpack(returned)
	if err != nil {
		return nil, err
	}
	return values[0].([]byte), nil
}

type BytesScriptDecoder[T any] struct {
	TypeName string // e.g., "DeploySuperchainOutput"
}

func (d *BytesScriptDecoder[T]) Decode(rawOutput []byte) (T, error) {
	var zero T
	outputType, err := GoStructToABITuple(reflect.TypeFor[T](), d.TypeName)
	if err != nil {
		return zero, fmt.Errorf("failed to create output type: %w", err)
	}

	args := abi.Arguments{{Type: outputType}}
	unpacked, err := args.Unpack(rawOutput)
	if err != nil {
		return zero, fmt.Errorf("failed to unpack output: %w", err)
	}

	if len(unpacked) != 1 {
		return zero, fmt.Errorf("expected 1 unpacked value, got %d", len(unpacked))
	}

	return ConvertAnonStructToTyped[T](unpacked[0])
}
