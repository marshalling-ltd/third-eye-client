# \FirmsAreaRecordHandlerApi

All URIs are relative to *http://127.0.0.1:8070*

Method | HTTP request | Description
------------- | ------------- | -------------
[**search_firms_area_records_handler**](FirmsAreaRecordHandlerApi.md#search_firms_area_records_handler) | **POST** /api/v1/firms/area-records/search | 
[**world_firms_area_records_handler**](FirmsAreaRecordHandlerApi.md#world_firms_area_records_handler) | **GET** /api/v1/firms/area-records/world | 



## search_firms_area_records_handler

> models::PagedResponseFirmsAreaRecord search_firms_area_records_handler(search_firms_area_records_schema, page, limit, order_by, desc)


Search FIRMS area records by source, acquisition time, day/night, and location radius. Only confirmed detections are returned: seen by another satellite within 1 km and one hour, or less than an hour old.

### Parameters


Name | Type | Description  | Required | Notes
------------- | ------------- | ------------- | ------------- | -------------
**search_firms_area_records_schema** | [**SearchFirmsAreaRecordsSchema**](SearchFirmsAreaRecordsSchema.md) | FIRMS area record search filters | [required] |
**page** | Option<**i64**> |  |  |
**limit** | Option<**i64**> |  |  |
**order_by** | Option<**String**> |  |  |
**desc** | Option<**bool**> |  |  |

### Return type

[**models::PagedResponseFirmsAreaRecord**](PagedResponse_FirmsAreaRecord.md)

### Authorization

[third_eye](../README.md#third_eye)

### HTTP request headers

- **Content-Type**: application/json
- **Accept**: application/json

[[Back to top]](#) [[Back to API list]](../README.md#documentation-for-api-endpoints) [[Back to Model list]](../README.md#documentation-for-models) [[Back to README]](../README.md)


## world_firms_area_records_handler

> Vec<models::FirmsFireGroup> world_firms_area_records_handler()


Confirmed fires of the whole world in the last 24 hours, grouped by squares of half a degree.

### Parameters

This endpoint does not need any parameter.

### Return type

[**Vec<models::FirmsFireGroup>**](FirmsFireGroup.md)

### Authorization

[third_eye](../README.md#third_eye)

### HTTP request headers

- **Content-Type**: Not defined
- **Accept**: application/json

[[Back to top]](#) [[Back to API list]](../README.md#documentation-for-api-endpoints) [[Back to Model list]](../README.md#documentation-for-models) [[Back to README]](../README.md)

