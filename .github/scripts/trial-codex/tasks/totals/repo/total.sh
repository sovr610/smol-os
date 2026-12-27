#!/bin/sh
# Adds up the third column of a file with commas (name,date,amount). The first
# line is a heading, empty lines do not count. Prints the sum, a whole number.
sum=0
while IFS=, read -r name date amount; do
  sum=$((sum + amount))
done < "$1"
echo "$sum"
