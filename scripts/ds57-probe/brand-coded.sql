WITH brand_dict AS (
 SELECT i_brand AS brand, CAST(row_number() OVER (ORDER BY i_brand) AS INTEGER) AS token
 FROM (SELECT DISTINCT i_brand FROM item WHERE i_brand IS NOT NULL) AS brands
), item_coded AS (
 SELECT i_item_sk, i_category, token
 FROM item LEFT JOIN brand_dict ON i_brand=brand
), agg_ids AS (
 SELECT i_category, token, cc_name, d_year, d_moy, SUM(cs_sales_price) AS sum_sales
 FROM item_coded JOIN catalog_sales ON cs_item_sk=i_item_sk
 JOIN date_dim ON cs_sold_date_sk=d_date_sk
 JOIN call_center ON cc_call_center_sk=cs_call_center_sk
 WHERE d_year=1999 OR (d_year=1998 AND d_moy=12) OR (d_year=2000 AND d_moy=1)
 GROUP BY i_category, token, cc_name, d_year, d_moy
), decoded AS (
 SELECT i_category, brand AS i_brand, cc_name, d_year, d_moy, sum_sales
 FROM agg_ids LEFT JOIN brand_dict ON agg_ids.token=brand_dict.token
), v1 AS (
 SELECT *, AVG(sum_sales) OVER (PARTITION BY i_category,i_brand,cc_name,d_year) AS avg_monthly_sales,
 RANK() OVER (PARTITION BY i_category,i_brand,cc_name ORDER BY d_year,d_moy) AS rn
 FROM decoded
), v2 AS
  (SELECT v1.i_category,
          v1.i_brand,
          v1.cc_name,
          v1.d_year,
          v1.d_moy,
          v1.avg_monthly_sales,
          v1.sum_sales,
          v1_lag.sum_sales psum,
          v1_lead.sum_sales nsum
   FROM v1,
        v1 v1_lag,
        v1 v1_lead
   WHERE v1.i_category = v1_lag.i_category
     AND v1.i_category = v1_lead.i_category
     AND v1.i_brand = v1_lag.i_brand
     AND v1.i_brand = v1_lead.i_brand
     AND v1. cc_name = v1_lag. cc_name
     AND v1. cc_name = v1_lead. cc_name
     AND v1.rn = v1_lag.rn + 1
     AND v1.rn = v1_lead.rn - 1)
SELECT *
FROM v2
WHERE d_year = 1999
  AND avg_monthly_sales > 0
  AND CASE
          WHEN avg_monthly_sales > 0 THEN abs(sum_sales - avg_monthly_sales) / avg_monthly_sales
          ELSE NULL
      END > 0.1
ORDER BY sum_sales - avg_monthly_sales NULLS FIRST, 1, 2, 3, 4, 5, 6, 7, 8, 9
LIMIT 100;

